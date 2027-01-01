//! The single place in mise that may elevate privileges.
//!
//! System package managers and declarative system mutations that require
//! root use this. Every elevated command logs its full argv before running
//! (at debug level for a write nobody asked for, see
//! [`run_with_input_quietly`]), never prompts for a password without a TTY,
//! suspends the progress display while it owns the terminal, and can be
//! disabled entirely with `system_packages.sudo = false`.

use std::io::{BufRead, IsTerminal, Write};
use std::process::{Child, Command, ExitStatus, Output, Stdio};

use jdx_err::bail;

use crate::multi_progress_report::{MultiProgressReport, ProgressPauseGuard};
use jdx_err::Result;
use mise_settings::Settings;
use mise_util::cmd::CmdLineRunner;

pub fn is_root() -> bool {
    #[cfg(unix)]
    {
        nix::unistd::geteuid().is_root()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Whether `system_packages.elevate_with` is set to an empty string, which
/// means commands run as the current user without an elevator (Termux, rootless
/// containers). Unset is different: it picks one from `PATH`.
fn elevation_disabled() -> bool {
    Settings::get()
        .system_packages
        .elevate_with
        .as_deref()
        .is_some_and(|cmd| cmd.trim().is_empty())
}

/// Whether commands run directly rather than through an elevator.
fn runs_unelevated() -> bool {
    is_root() || elevation_disabled()
}

/// The command used to elevate: `system_packages.elevate_with` when set,
/// otherwise the first of `sudo`, `run0` and `doas` on `PATH`. Falls back to
/// `sudo` when none is installed so errors name the conventional tool.
pub fn elevator() -> String {
    if let Some(cmd) = Settings::get()
        .system_packages
        .elevate_with
        .as_deref()
        .map(str::trim)
        .filter(|cmd| !cmd.is_empty())
    {
        return cmd.to_string();
    }
    ["sudo", "run0", "doas"]
        .into_iter()
        .find(|cmd| mise_util::file::which(cmd).is_some())
        .unwrap_or("sudo")
        .to_string()
}

/// The flag that makes doas or run0 fail instead of prompting. mise adds it to
/// the real command rather than probing with `true`, because a rule may allow
/// the requested command without allowing anything else.
fn noninteractive_flag(elevator: &str) -> Option<&'static str> {
    match std::path::Path::new(elevator).file_name()?.to_str()? {
        "doas" => Some("-n"),
        "run0" => Some("--no-ask-password"),
        _ => None,
    }
}

/// Whether `SUDO_ASKPASS` names a helper, so `sudo -A` can get a password
/// without a terminal. `mise bootstrap remote` sets it on hosts whose sudo it
/// answers from the controlling machine.
fn askpass_configured() -> bool {
    std::env::var_os("SUDO_ASKPASS").is_some_and(|helper| !helper.is_empty())
}

/// The sudo flags a helper that runs `sudo` itself (an AUR helper) must be given so that,
/// with `prompt = false`, it never waits on the terminal: `-A` when `SUDO_ASKPASS` can
/// answer, `-n` otherwise, so a password requirement fails at once. Nothing when prompts
/// are allowed.
pub fn helper_sudo_flags() -> Option<&'static str> {
    mise_util::env::prompts_disabled().then_some(if askpass_configured() { "-A" } else { "-n" })
}

fn is_sudo(elevator: &str) -> bool {
    std::path::Path::new(elevator)
        .file_name()
        .is_some_and(|name| name == "sudo")
}

/// Whether someone can answer a password prompt on the terminal. `prompt = false` says
/// nobody does, whatever the terminal looks like, so sudo then takes the unattended path:
/// `sudo -A` when `SUDO_ASKPASS` is set, `sudo -n` otherwise.
fn attended() -> bool {
    console::user_attended_stderr() && !mise_util::env::prompts_disabled()
}

static NO_PROMPT_INSPECTION: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// While on, read-only inspections that need root skip themselves instead of
/// elevating, unless elevation works without asking for a password. Used by
/// `mise bootstrap plan --unprivileged`, which `mise bootstrap remote status`
/// runs on hosts with nobody at a terminal, and by the plan a bootstrap takes
/// for its last-applied record. Changes are never made in this mode: turn it
/// off before applying anything.
pub fn set_inspection_without_prompt(on: bool) {
    NO_PROMPT_INSPECTION.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether elevated commands must fail rather than ask for a password: set by
/// [`set_inspection_without_prompt`] or inside [`without_prompt`]. The real
/// command then runs as `sudo -n` (or doas/run0 with their no-prompt flag),
/// because a rule may allow `sudo -n true` without allowing mise's helper.
pub fn prompts_disabled() -> bool {
    NO_PROMPT_INSPECTION.load(std::sync::atomic::Ordering::Relaxed)
        || NO_PROMPT_SCOPES.load(std::sync::atomic::Ordering::Relaxed) > 0
}

/// Open [`without_prompt`] scopes; prompts stay off until the last one ends.
static NO_PROMPT_SCOPES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Run `f` with [`prompts_disabled`] on. Scopes nest, also across threads.
pub fn without_prompt<T>(f: impl FnOnce() -> T) -> T {
    struct Scope;
    impl Drop for Scope {
        fn drop(&mut self) {
            NO_PROMPT_SCOPES.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    NO_PROMPT_SCOPES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let _scope = Scope;
    f()
}

/// Whether an inspection that needs root should be reported as unknown
/// rather than run, under [`set_inspection_without_prompt`].
pub fn inspection_needs_prompt() -> bool {
    NO_PROMPT_INSPECTION.load(std::sync::atomic::Ordering::Relaxed) && !can_try_without_prompt()
}

/// Whether an elevated command is worth trying under [`prompts_disabled`]:
/// it runs as `sudo -n` (or with doas/run0's flag) and a refusal comes back
/// as [`PasswordRequired`], so a rule that allows only mise's helper works.
fn can_try_without_prompt() -> bool {
    if is_root() {
        return true;
    }
    if elevation_disabled() || !Settings::get().system_packages.sudo {
        return false;
    }
    let elevator = elevator();
    (is_sudo(&elevator) || noninteractive_flag(&elevator).is_some())
        && mise_util::file::which(&elevator).is_some()
}

/// Whether this process can run a command as root without anyone typing a
/// password: it is root, or sudo is allowed and `sudo -n true` succeeds (a
/// NOPASSWD rule or cached credentials). doas and run0 cannot be probed this
/// way, so they count as needing a prompt. Checked on every call: a run that
/// asked for a password since then can elevate without one now.
pub fn elevates_without_prompt() -> bool {
    if is_root() {
        return true;
    }
    if elevation_disabled() || !Settings::get().system_packages.sudo {
        return false;
    }
    let elevator = elevator();
    is_sudo(&elevator)
        && mise_util::file::which(&elevator).is_some()
        && Command::new(&elevator)
            .args(["-n", "true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
}

/// A sudo command line that asks nobody at a terminal, from [`unprompted`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnpromptedCommand {
    sudo: String,
    /// The `SUDO_ASKPASS` helper answers (`sudo -A`); otherwise sudo fails
    /// instead of asking (`sudo -n`).
    askpass: bool,
    program: String,
    args: Vec<String>,
}

/// How a command run by [`UnpromptedCommand::run`] ended. `stderr` is what
/// sudo and the command wrote there, with sudo's own messages in English; it
/// has not been shown to the user.
#[derive(Debug)]
pub struct UnpromptedOutput {
    pub status: std::process::ExitStatus,
    pub stderr: String,
}

impl UnpromptedCommand {
    /// The full command line, for logging and `--dry-run`.
    pub fn argv(&self) -> Vec<String> {
        let flag = if self.askpass { "-A" } else { "-n" };
        [&self.sudo, flag, &self.program]
            .into_iter()
            .map(str::to_string)
            .chain(self.args.iter().cloned())
            .collect()
    }

    /// Whether sudo says it would run the command, asked without running
    /// anything: for showing a command, as in a dry run. Do not let a no
    /// decide whether to [`run`](Self::run), which is the only exact answer.
    ///
    /// The question is `sudo -n -l program args...`, about this very command:
    /// a rule may allow `true` but not `program`, or the reverse. sudoers'
    /// `listpw` decides whether listing needs a password, so the answer is
    /// wrong both ways. By default one `NOPASSWD` rule for any command is
    /// enough to list, and a command that is allowed only with a password
    /// then gets a yes although `sudo -n` refuses to run it. With
    /// `listpw=always` listing needs a password, and a command that a
    /// `NOPASSWD` rule lets sudo run gets a no.
    ///
    /// With a `SUDO_ASKPASS` helper the answer is yes and sudo is not asked,
    /// so that a dry run does not call the helper.
    pub fn expected_to_run(&self) -> bool {
        self.askpass || policy_allows(&self.sudo, &self.program, &self.args)
    }

    /// Run it. Nothing can prompt: `sudo -n` fails instead of asking, `sudo -A`
    /// asks its helper, and the command gets no stdin. A sudo that refuses is
    /// not an error here: the caller reads `status` and `stderr` and decides,
    /// because sudo's refusal and the command's own failure both exit non-zero.
    pub fn run(&self) -> Result<UnpromptedOutput> {
        let argv = self.argv();
        let _progress_pause = pause_progress_for_child();
        log::info!("$ {}", argv.join(" "));
        let output = Command::new(&argv[0])
            .args(&argv[1..])
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::piped())
            .output()?;
        Ok(UnpromptedOutput {
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// The sudo command line that runs `program args...` as root with nobody
/// typing a password at a terminal, or fails: `sudo -n`, or `sudo -A` when
/// there is no terminal and a `SUDO_ASKPASS` helper, as in [`run`].
///
/// For a step that also has an unelevated way that asks for a password of its
/// own, such as a user's `chsh`: it tries root first, which asks for nothing,
/// and falls back to its own way when sudo refuses. Whether sudo will refuse
/// is only known by running it; see [`UnpromptedCommand::expected_to_run`].
///
/// `None` as root, when elevation is turned off, and for doas and run0.
pub fn unprompted(program: &str, args: &[String]) -> Option<UnpromptedCommand> {
    if runs_unelevated() || !Settings::get().system_packages.sudo {
        return None;
    }
    let sudo = elevator();
    if !is_sudo(&sudo) || mise_util::file::which(&sudo).is_none() {
        return None;
    }
    Some(UnpromptedCommand {
        sudo,
        askpass: answers_from_askpass(),
        program: program.to_string(),
        args: args.to_vec(),
    })
}

/// `sudo -n -l program args...`: exits 0 when the policy lets this user run
/// the command, without running it and without asking for a password.
fn policy_allows(sudo: &str, program: &str, args: &[String]) -> bool {
    Command::new(sudo)
        .args(["-n", "-l", program])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Whether [`run`] would call `sudo -A`, as [`build_argv`] and
/// [`check_elevation`] decide it.
fn answers_from_askpass() -> bool {
    if runs_unelevated() || !Settings::get().system_packages.sudo || prompts_disabled() {
        return false;
    }
    let elevator = elevator();
    is_sudo(&elevator)
        && mise_util::file::which(&elevator).is_some()
        && !attended()
        && askpass_configured()
}

/// The argv that [`run`] would execute, including the `sudo` prefix when
/// elevation would be used. For logging and `--dry-run`.
pub fn argv(program: &str, args: &[String]) -> Vec<String> {
    argv_with_env(program, args, &[])
}

pub fn argv_with_env(program: &str, args: &[String], envs: &[(String, String)]) -> Vec<String> {
    if !runs_unelevated() && Settings::get().system_packages.sudo {
        build_argv(program, args, envs, !attended() || prompts_disabled())
    } else {
        std::iter::once(program.to_string())
            .chain(args.iter().cloned())
            .collect()
    }
}

/// Quote words for a shell, leaving `NAME=value` assignments and `--opt=value`
/// options readable by quoting only the value.
pub fn join_quoted<S: AsRef<str>>(words: &[S]) -> String {
    words
        .iter()
        .map(|word| {
            let word = word.as_ref();
            match word.split_once('=') {
                Some((name, value))
                    if !name.is_empty()
                        && name
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')) =>
                {
                    format!("{name}={}", shell_words::quote(value))
                }
                _ => shell_words::quote(word).into_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The command to give a user who must run it themselves: always elevated, and
/// without the no-prompt flag so a password can be typed.
fn manual_command(program: &str, args: &[String], envs: &[(String, String)]) -> String {
    join_quoted(&build_argv(program, args, envs, false))
}

fn build_argv(
    program: &str,
    args: &[String],
    envs: &[(String, String)],
    noninteractive: bool,
) -> Vec<String> {
    build_argv_with_elevator(&elevator(), program, args, envs, noninteractive)
}

fn build_argv_with_elevator(
    elevator: &str,
    program: &str,
    args: &[String],
    envs: &[(String, String)],
    noninteractive: bool,
) -> Vec<String> {
    let flag = noninteractive_flag(elevator);
    let is_run0 = flag == Some("--no-ask-password");
    // sudo has been probed with `sudo -n true` when unattended; without
    // prompts the real command must not ask either, not even through askpass
    // `prompt = false` is the same promise for a command that runs on a terminal: sudo
    // gets `-n` unless askpass answers, so a command-specific password rule fails at once
    let no_prompt = prompts_disabled() || mise_util::env::prompts_disabled();
    let flag = flag.or_else(|| {
        (is_sudo(elevator) && no_prompt && !(askpass_configured() && !prompts_disabled()))
            .then_some("-n")
    });
    let askpass =
        noninteractive && is_sudo(elevator) && !prompts_disabled() && askpass_configured();
    let mut argv = vec![elevator.to_string()];
    argv.extend(flag.filter(|_| noninteractive).map(str::to_string));
    if askpass {
        argv.push("-A".to_string());
    }
    if is_run0 {
        // run0 passes env vars itself, so the authorized command stays the
        // program rather than `env`
        argv.extend(envs.iter().map(|(k, v)| format!("--setenv={k}={v}")));
    } else if !envs.is_empty() {
        // sudo and doas reset the environment by default; pass env vars
        // through `env` so they reach the elevated command
        argv.push("env".to_string());
        argv.extend(envs.iter().map(|(k, v)| format!("{k}={v}")));
    }
    argv.push(program.to_string());
    argv.extend(args.iter().cloned());
    argv
}

/// Elevation mode for helper subprocesses (e.g. the brew cask shim) that may
/// need sudo themselves. Mirrors [`run`]'s policy without running anything:
/// - `"interactive"`: sudo may prompt on the controlling TTY (also returned
///   when already root — the subprocess won't elevate at euid 0 anyway)
/// - `"askpass"`: no TTY, but `SUDO_ASKPASS` can answer; the subprocess
///   uses `sudo -A`
/// - `"noninteractive"`: no TTY; the subprocess must use `sudo -n` so it
///   fails instead of hanging on a password prompt
/// - `"deny"`: elevation is disabled or sudo is unavailable
#[cfg(unix)]
pub fn subprocess_mode() -> &'static str {
    if is_root() {
        "interactive"
    } else if elevation_disabled()
        || !Settings::get().system_packages.sudo
        || mise_util::file::which("sudo").is_none()
    {
        // the brew cask shim only knows how to call sudo
        "deny"
    } else if attended() {
        "interactive"
    } else if askpass_configured() {
        "askpass"
    } else {
        "noninteractive"
    }
}

/// Suspend the animated progress display for as long as the returned guard is
/// held, because the child about to be spawned owns the terminal.
///
/// Every elevated helper here inherits stdio so that sudo's `Password:` prompt
/// reaches the user. The progress renderer repaints on its own interval,
/// though, so without this it overwrites the prompt on the next frame and the
/// command reads as hung — stdin is connected and typing the password blind
/// works, but nothing on screen says mise is waiting.
///
/// Unconditional, and held for the child's whole lifetime rather than just the
/// prompt. Whether sudo will prompt is not the deciding question: the child has
/// the terminal either way, so its own output would corrupt the display too.
/// This is what `--raw` already achieves by disabling the renderer outright.
/// [`MultiProgressReport::pause_progress`] is reference-counted and already
/// no-ops when no renderer is animating, so there is nothing to pre-filter.
fn pause_progress_for_child() -> Option<ProgressPauseGuard> {
    MultiProgressReport::try_get().map(|report| report.pause_progress())
}

/// Run `program args...`, elevating with sudo when not running as root.
///
/// - root: runs the command directly (containers/CI)
/// - interactive TTY: runs `sudo program args...` with inherited stdio so
///   sudo can prompt for a password
/// - non-interactive: only proceeds if sudo works without a password
///   (`sudo -n`); otherwise errors with the exact command to run manually
/// - `system_packages.sudo = false`: never elevates; errors if not root
pub fn run(program: &str, args: &[String], envs: &[(String, String)]) -> Result<()> {
    let argv = argv_with_env(program, args, envs);
    // the copy-pasteable fallback must include the env vars the automated
    // path would have set (e.g. DEBIAN_FRONTEND=noninteractive)
    let manual_cmd = manual_command(program, args, envs);
    ensure_elevation_available(&manual_cmd)?;
    attempt(&manual_cmd, || execute(&argv, envs))
}

/// Run `program args...` as the current user, whatever the elevation settings
/// say, for a package manager that must not run as root (apt in Termux). Logs
/// and shares the terminal as [`run`] does.
pub fn run_unelevated(program: &str, args: &[String], envs: &[(String, String)]) -> Result<()> {
    let argv = std::iter::once(program.to_string())
        .chain(args.iter().cloned())
        .collect::<Vec<_>>();
    execute(&argv, envs)
}

fn execute(argv: &[String], envs: &[(String, String)]) -> Result<()> {
    let _progress_pause = pause_progress_for_child();
    log::info!("$ {}", argv.join(" "));
    let mut cmd = CmdLineRunner::new(&argv[0]);
    for arg in &argv[1..] {
        cmd = cmd.arg(arg);
    }
    for (k, v) in envs {
        cmd = cmd.env(k, v);
    }
    // inherited stdio: sudo password prompts and apt progress go straight to
    // the user's terminal
    cmd.raw(true).execute()
}

/// Run `program args...` elevated, with the child's working directory bound to
/// `dir` via `fchdir` so relative arguments resolve from that exact directory
/// inode.
///
/// Elevation policy is identical to [`run`]. The difference is that callers can
/// pass *relative* names which cannot be redirected: a pathname handed to an
/// elevated recursive operation would be re-resolved by the child, so a
/// same-uid replacement of a component between validation and execution could
/// point it somewhere else. Binding the child's cwd to a descriptor the caller
/// already verified removes that window.
///
/// stdio is inherited so a sudo password prompt still reaches the terminal.
#[cfg(unix)]
pub fn run_in_dir<Fd: std::os::fd::AsFd>(program: &str, args: &[String], dir: Fd) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    use jdx_err::WrapErr;

    let argv = argv_with_env(program, args, &[]);
    let manual_cmd = manual_command(program, args, &[]);
    ensure_elevation_available(&manual_cmd)?;
    attempt(&manual_cmd, || {
        let _progress_pause = pause_progress_for_child();
        log::info!("$ {}", argv.join(" "));
        let raw = dir.as_fd().as_raw_fd();
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        // SAFETY: `fchdir` is async-signal-safe and only alters the child's working
        // directory. `raw` stays open in the parent across the spawn, and CLOEXEC
        // (if set) only takes effect at exec, after pre_exec has run.
        unsafe {
            cmd.pre_exec(move || {
                if nix::libc::fchdir(raw) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let status = cmd
            .status()
            .wrap_err_with(|| format!("failed to run {}", argv.join(" ")))?;
        if !status.success() {
            bail!("{} failed", argv.join(" "));
        }
        Ok(())
    })
}

/// Run an elevated command and capture its output.
///
/// Interactive callers authenticate with an inherited `sudo -v` first so a
/// password prompt is never hidden inside captured stderr. Non-interactive
/// callers retain [`ensure_elevation_available`]'s fail-fast `sudo -n` check.
pub fn output(program: &str, args: &[String], envs: &[(String, String)]) -> Result<Output> {
    let argv = argv_with_env(program, args, envs);
    let manual_cmd = manual_command(program, args, envs);
    ensure_elevation_available(&manual_cmd)?;
    let interactive = !runs_unelevated()
        && Settings::get().system_packages.sudo
        && attended()
        && !prompts_disabled();
    if interactive && is_sudo(&argv[0]) {
        let _progress_pause = pause_progress_for_child();
        CmdLineRunner::new(&argv[0]).arg("-v").raw(true).execute()?;
    }
    // doas and run0 have no `-v`; they prompt on the terminal while the command
    // runs, so keep the progress display off it and give them stdin
    let _progress_pause = (interactive && !is_sudo(&argv[0]))
        .then(pause_progress_for_child)
        .flatten();
    log::info!("$ {}", argv.join(" "));
    let mut cmd = Command::new(&argv[0]);
    if interactive && !is_sudo(&argv[0]) {
        cmd.stdin(Stdio::inherit());
    }
    let mut output = cmd
        .args(&argv[1..])
        .envs(envs.iter().map(|(key, value)| (key, value)))
        .output()?;
    if !output.status.success()
        && let Some(hint) = manual_hint(&manual_cmd)
    {
        // callers report the captured stderr, so put the retry hint there
        output
            .stderr
            .extend_from_slice(format!("\n{hint}").as_bytes());
    }
    Ok(output)
}

/// Reads `export` lines on stdin into the environment, then becomes `"$@"`. The
/// lines are never in a variable, whose name could be one that they export.
const PRIVATE_ENV_SCRIPT: &str = r#"set -eu; eval "$(cat)"; exec "$@" </dev/null"#;

/// One `export NAME='value'` line per variable, for a shell to `eval`. The
/// names must be valid shell variable names.
pub fn export_lines(envs: &[(String, String)]) -> String {
    let mut lines = String::new();
    for (name, value) in envs {
        // always single-quoted: an unquoted `{a,b}` would be brace-expanded
        // by a bash `sh`
        let quoted = value.replace('\'', r#"'\''"#);
        lines.push_str(&format!("export {name}='{quoted}'\n"));
    }
    lines
}

/// The arguments for `sh` that run `program args...` under [`PRIVATE_ENV_SCRIPT`].
fn private_env_args(program: &str, args: &[String]) -> Vec<String> {
    ["-c", PRIVATE_ENV_SCRIPT, "sh", program]
        .into_iter()
        .map(str::to_string)
        .chain(args.iter().cloned())
        .collect()
}

/// The command that runs `program args...` elevated and reads its environment
/// from stdin (see [`write_private_env`]), so the values are on no command line
/// and in no log or error.
fn private_env_command(program: &str, args: &[String]) -> Result<Command> {
    const HINT: &str = "Re-run this mise command as root. The command gets secrets \
        from mise, so it cannot be run by itself.";
    check_elevation(&elevator(), HINT, HINT, true)?;
    // the command it runs, without the shell that reads the environment
    log::info!("$ {}", argv(program, args).join(" "));
    let argv = argv("sh", &private_env_args(program, args));
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]).stdin(Stdio::piped());
    Ok(command)
}

/// An elevator that refuses exits without reading stdin, so this can fail with
/// a broken pipe: wait for the child first and report its status.
fn write_private_env(child: &mut Child, envs: &[(String, String)]) -> std::io::Result<()> {
    child
        .stdin
        .take()
        .expect("piped stdin is available")
        .write_all(export_lines(envs).as_bytes())
}

/// Let `sudo` ask for a password with the terminal to itself, before a command
/// whose output is captured. doas and run0 have nothing like `sudo -v`: they
/// prompt on the terminal while the command runs, so this returns a guard that
/// keeps the progress display off it.
fn authenticate_before_capture() -> Result<Option<ProgressPauseGuard>> {
    let elevator = elevator();
    if !Settings::get().system_packages.sudo
        || !attended()
        || prompts_disabled()
        || mise_util::file::which(&elevator).is_none()
    {
        return Ok(None);
    }
    let progress_pause = pause_progress_for_child();
    if is_sudo(&elevator) {
        CmdLineRunner::new(&elevator)
            .arg("-v")
            .raw(true)
            .execute()?;
        return Ok(None);
    }
    Ok(progress_pause)
}

/// Copy the lines of `from` to `to` with registered secrets redacted.
fn copy_redacted(from: impl std::io::Read, mut to: impl Write) {
    let mut from = std::io::BufReader::new(from);
    let mut line = vec![];
    while from.read_until(b'\n', &mut line).is_ok_and(|read| read > 0) {
        let text = mise_util::redactions::redact_output_by_line(&String::from_utf8_lossy(&line));
        // keep reading when nothing takes the output, so the child can go on
        let _ = to.write_all(text.as_bytes()).and_then(|()| to.flush());
        line.clear();
    }
}

/// Run `program args...`, elevated if `elevate` is set, with `envs` that hold
/// secrets, which must be registered for redaction. Unlike [`run`], this keeps
/// them off the elevator's command line, which other users can read, and
/// redacts them in what the command prints.
pub fn run_with_private_env(
    program: &str,
    args: &[String],
    envs: &[(String, String)],
    elevate: bool,
) -> Result<()> {
    let elevate = elevate && !runs_unelevated();
    if elevate {
        authenticate_before_capture()?;
    }
    let _progress_pause = pause_progress_for_child();
    let mut command = if elevate {
        private_env_command(program, args)?
    } else {
        log::info!("$ {program} {}", shell_words::join(args));
        let mut command = Command::new(program);
        command
            .args(args)
            .envs(envs.iter().map(|(key, value)| (key, value)));
        command
    };
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().expect("piped stdout is available");
    let stderr = child.stderr.take().expect("piped stderr is available");
    let written = std::thread::scope(|scope| {
        scope.spawn(|| copy_redacted(stdout, std::io::stdout()));
        scope.spawn(|| copy_redacted(stderr, std::io::stderr()));
        if elevate {
            write_private_env(&mut child, envs)
        } else {
            Ok(())
        }
    });
    let status = child.wait()?;
    if !status.success() {
        bail!("{program} {} failed with {status}", shell_words::join(args));
    }
    written?;
    Ok(())
}

/// The argv that runs `program args...` elevated with the variables `names` of the
/// elevator's own environment, so the values are on no command line and stdin stays
/// free for the program.
fn argv_keeping_env(elevator: &str, mut argv: Vec<String>, names: &[&str]) -> Result<Vec<String>> {
    if names.is_empty() {
        return Ok(argv);
    }
    let options = if is_sudo(elevator) {
        vec![format!("--preserve-env={}", names.join(","))]
    } else if noninteractive_flag(elevator) == Some("--no-ask-password") {
        names
            .iter()
            .map(|name| format!("--setenv={name}"))
            .collect()
    } else {
        bail!(
            "{elevator} cannot pass secrets to a command on a terminal. Set system_packages.elevate_with to sudo or run0, or re-run this mise command as root"
        );
    };
    argv.splice(1..1, options);
    Ok(argv)
}

/// Run `program args...`, elevated if `elevate` is set, with the terminal and stdin
/// of this process, and return its status. `secrets` are variables whose values must
/// be registered for redaction: they are redacted in stdout and stderr where those
/// are not a terminal. On a terminal the program has it to itself, so nothing can be.
///
/// On Unix the program replaces this process when there is nothing to redact.
pub fn run_on_terminal(
    program: &str,
    args: &[String],
    secrets: &[(String, String)],
    elevate: bool,
) -> Result<ExitStatus> {
    let argv = if elevate && !runs_unelevated() {
        const HINT: &str = "Re-run this mise command as root.";
        let elevator = elevator();
        check_elevation(&elevator, HINT, HINT, true)?;
        let names = secrets
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        argv_keeping_env(&elevator, argv(program, args), &names)?
    } else {
        std::iter::once(program.to_string())
            .chain(args.iter().cloned())
            .collect()
    };
    log::debug!("$ {}", argv.join(" "));
    let _progress_pause = pause_progress_for_child();
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .envs(secrets.iter().map(|(key, value)| (key, value)));
    let redact_stdout = !secrets.is_empty() && !std::io::stdout().is_terminal();
    let redact_stderr = !secrets.is_empty() && !std::io::stderr().is_terminal();
    #[cfg(unix)]
    if !redact_stdout && !redact_stderr {
        use std::os::unix::process::CommandExt;
        let error = command.exec();
        bail!("failed to run {}: {error}", argv[0]);
    }
    // mise waits for the program when a signal asks it to stop, and passes the signal on
    #[cfg(unix)]
    let _program = mise_util::wind_down::program();
    #[cfg(unix)]
    if mise_util::wind_down::requested() {
        bail!("interrupted before {program} started");
    }
    // Ctrl-C reaches the program too: wait for how it ends
    crate::ctrlc::exit_on_ctrl_c(false);
    // one pipe for `>log 2>&1`, so what the program writes stays in order
    let shared = if redact_stdout && redact_stderr && mise_util::output::same_destination() {
        let (reader, writer) = std::io::pipe()?;
        command.stdout(writer.try_clone()?).stderr(writer);
        Some(reader)
    } else {
        if redact_stdout {
            command.stdout(Stdio::piped());
        }
        if redact_stderr {
            command.stderr(Stdio::piped());
        }
        None
    };
    let mut child = command.spawn()?;
    // for a SIGINT that is sent to mise alone
    let _tracked = mise_util::cmd::RunningPidGuard::new(Some(child.id()));
    // it holds the writing end of the shared pipe
    drop(command);
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let (status, copied) = std::thread::scope(|scope| {
        let copies = [
            shared.map(|from| scope.spawn(|| copy_redacted_bytes(from, std::io::stdout()))),
            stdout.map(|from| scope.spawn(|| copy_redacted_bytes(from, std::io::stdout()))),
            stderr.map(|from| scope.spawn(|| copy_redacted_bytes(from, std::io::stderr()))),
        ];
        let status = wait_passing_termination(&mut child, program);
        let copied = copies
            .into_iter()
            .flatten()
            .try_for_each(|copy| copy.join().expect("copying output does not panic"));
        (status, copied)
    });
    let status = status?;
    if status.success()
        && let Err(error) = copied
    {
        bail!("failed to write the output of {program}: {error}");
    }
    Ok(status)
}

/// Wait for `child`, and pass on a SIGTERM or SIGHUP that mise gets.
#[cfg(unix)]
fn wait_passing_termination(
    child: &mut std::process::Child,
    program: &str,
) -> std::io::Result<ExitStatus> {
    let mut passed = false;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if !passed
            && let Some(signal) = mise_util::wind_down::termination_signal()
                .and_then(|signal| nix::sys::signal::Signal::try_from(signal).ok())
        {
            passed = true;
            // not reaped yet, so the PID is still its own
            let pid = nix::unistd::Pid::from_raw(child.id() as i32);
            if let Err(error) = nix::sys::signal::kill(pid, signal) {
                // such as sudo, which runs as root
                log::warn!("failed to pass {signal} on to {program}: {error}");
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[cfg(not(unix))]
fn wait_passing_termination(
    child: &mut std::process::Child,
    _program: &str,
) -> std::io::Result<ExitStatus> {
    child.wait()
}

/// Copy `from` to `to` as it arrives with registered secrets redacted and every other
/// byte as it is, such as a database dump. Stops when nothing takes the output, so
/// the program sees a closed pipe as it would without mise.
fn copy_redacted_bytes(mut from: impl std::io::Read, mut to: impl Write) -> std::io::Result<()> {
    let mut redactor = mise_util::redactions::StreamRedactor::default();
    let mut chunk = vec![0; 64 * 1024];
    loop {
        let read = match from.read(&mut chunk) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            read => read?,
        };
        let output = if read == 0 {
            redactor.finish()
        } else {
            redactor.push(&chunk[..read])
        };
        match to.write_all(&output).and_then(|()| to.flush()) {
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
            written => written?,
        }
        if read == 0 {
            return Ok(());
        }
    }
}

/// Like [`output`], for `envs` that hold secrets. See [`run_with_private_env`].
pub fn output_with_private_env(
    program: &str,
    args: &[String],
    envs: &[(String, String)],
) -> Result<Output> {
    if runs_unelevated() {
        return output(program, args, envs);
    }
    let _progress_pause = authenticate_before_capture()?;
    let mut child = private_env_command(program, args)?
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let written = write_private_env(&mut child, envs);
    let output = child.wait_with_output()?;
    if output.status.success() {
        written?;
    }
    Ok(output)
}

/// Run an elevated command and capture its output, for a read-only check
/// nobody asked for (such as looking for a leftover first-run sudo grant
/// inside a root-only `/etc/sudoers.d`).
///
/// It never prompts, logs its argv at debug level, and returns
/// [`PasswordRequired`] when the elevator refuses the command.
pub fn output_quietly(program: &str, args: &[String], envs: &[(String, String)]) -> Result<Output> {
    without_prompt(|| {
        let argv = argv_with_env(program, args, envs);
        let manual_cmd = manual_command(program, args, envs);
        ensure_elevation_available(&manual_cmd)?;
        log::debug!("$ {}", argv.join(" "));
        run_output_quietly(&argv, envs, !runs_unelevated())
    })
}

fn run_output_quietly(
    argv: &[String],
    envs: &[(String, String)],
    elevated: bool,
) -> Result<Output> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .envs(envs.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::null());
    if elevated {
        cmd.env("LC_ALL", "C");
    }
    let output = cmd.output()?;
    if !output.status.success()
        && elevated
        && is_password_refusal(&String::from_utf8_lossy(&output.stderr))
    {
        return Err(PasswordRequired.into());
    }
    Ok(output)
}

/// Run one elevated helper with its private payload on stdin.
///
/// Unlike [`run`], the payload is never included in argv, logs, or the manual
/// fallback. This is the transport used for typed privileged bootstrap plans.
pub fn run_with_input(program: &str, args: &[String], input: &[u8]) -> Result<()> {
    run_with_reader(program, args, input)
}

/// Stream a prepared payload without keeping tool archives in memory.
pub fn run_with_reader(
    program: &str,
    args: &[String],
    mut input: impl std::io::Read,
) -> Result<()> {
    let argv = argv(program, args);
    ensure_stdin_elevation_available()?;
    let _progress_pause = pause_progress_for_child();
    log::info!("$ {}", argv.join(" "));
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin is available");
    // The helper may exit (and close its stdin) before the payload is fully
    // written; reap it and report its status ahead of the resulting copy error.
    let copied = std::io::copy(&mut input, &mut stdin);
    drop(stdin);
    let status = child.wait()?;
    if !status.success() {
        bail!(
            "elevated helper `{program} {}` failed with {status}",
            args.join(" ")
        );
    }
    copied?;
    Ok(())
}

/// Run one elevated helper with its private payload on stdin, for a write
/// nobody asked for, such as the record of a bootstrap run.
///
/// It never prompts, and nothing reaches the terminal. The argv is logged at
/// debug level: printed after the run's own output, a bare helper command
/// line reads as a second apply nobody confirmed. The elevator's output is
/// kept for the error instead of being shown, because a rule may allow
/// `sudo -n true` without allowing the helper, and the caller then goes
/// without the write.
pub fn run_with_input_quietly(program: &str, args: &[String], input: &[u8]) -> Result<()> {
    without_prompt(|| {
        let argv = argv(program, args);
        ensure_stdin_elevation_available()?;
        log::debug!("$ {}", argv.join(" "));
        run_captured(&argv, input)
    })
}

/// Run `argv` with `input` on stdin and nothing on the terminal. A failure
/// carries what the command wrote to stderr.
fn run_captured(argv: &[String], input: &[u8]) -> Result<()> {
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // an elevator that refuses exits without reading stdin, so the write can
    // fail with a broken pipe; wait for it first and report its status
    let written = child
        .stdin
        .take()
        .expect("piped stdin is available")
        .write_all(input);
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!(
            "`{}` failed with {}: {}",
            argv.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    written?;
    Ok(())
}

/// Run one elevated helper with a private stdin payload and capture stdout.
/// Stderr remains attached to the terminal for sudo prompts and diagnostics.
pub fn run_with_input_output(program: &str, args: &[String], input: &[u8]) -> Result<Vec<u8>> {
    let argv = argv(program, args);
    if !prompts_disabled() {
        // without prompts the command itself says whether it needs a password
        ensure_stdin_elevation_available()?;
    }
    let _progress_pause = pause_progress_for_child();
    log::info!("$ {}", argv.join(" "));
    // without prompts, keep the elevator's stderr to tell its refusal apart
    // from the helper failing; English messages make that refusal matchable
    let refusal_possible =
        (prompts_disabled() || mise_util::env::prompts_disabled()) && !runs_unelevated();
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    if refusal_possible {
        command.stderr(Stdio::piped()).env("LC_ALL", "C");
    } else {
        command.stderr(Stdio::inherit());
    }
    let mut child = command.spawn()?;
    // an elevator that refuses exits without reading stdin, so the write can
    // fail with a broken pipe; wait for it first and report its status
    let written = child
        .stdin
        .take()
        .expect("piped stdin is available")
        .write_all(input);
    let output = child.wait_with_output()?;
    if refusal_possible {
        // whether the helper failed matters more than whether anyone reads why
        let _ = mise_util::output::stderr().write_all(&output.stderr);
    }
    if !output.status.success() {
        if refusal_possible && is_password_refusal(&String::from_utf8_lossy(&output.stderr)) {
            return Err(PasswordRequired.into());
        }
        bail!("elevated bootstrap helper failed with {}", output.status);
    }
    written?;
    Ok(output.stdout)
}

/// The elevator refused to run a command without a password, under
/// [`prompts_disabled`]. Callers that only inspect report the state as
/// unknown; any other failure is a real one.
#[derive(Debug)]
pub struct PasswordRequired;

impl std::fmt::Display for PasswordRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("elevation needs a password")
    }
}

impl std::error::Error for PasswordRequired {}

/// sudo says `a password is required`; doas `Authentication required`; run0
/// `Interactive authentication required`.
fn is_password_refusal(stderr: &str) -> bool {
    // doas and sudo also refuse a command no rule allows; only the elevator's
    // own line counts, so the helper failing with EPERM stays an error
    stderr.lines().any(|line| {
        let line = line.trim().to_ascii_lowercase();
        line.contains("password is required")
            || line.contains("authentication required")
            // sudo before 1.9 prefixes these with `sudo:`, later ones do not
            || line.contains("is not in the sudoers file")
            || (line.starts_with("sudo:") && line.contains("is not allowed to"))
            || (line.starts_with("sorry, user ") && line.contains("is not allowed to execute"))
            || line == "doas: operation not permitted"
            // `Defaults requiretty`, with no terminal to prompt on anyway
            || line.ends_with("you must have a tty to run sudo")
    })
}

fn attempt<T>(manual_cmd: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
    f().map_err(|err| with_manual_hint(err, manual_cmd))
}

/// doas and run0 get a no-prompt flag on the real command when mise has no TTY,
/// so a password requirement surfaces as the command failing. Say how to retry.
fn manual_hint(manual_cmd: &str) -> Option<String> {
    let elevator = elevator();
    if runs_unelevated() || attended() || noninteractive_flag(&elevator).is_none() {
        return None;
    }
    Some(format!(
        "if {elevator} needs a password, run manually:\n  {manual_cmd}"
    ))
}

fn with_manual_hint(err: jdx_err::Report, manual_cmd: &str) -> jdx_err::Report {
    match manual_hint(manual_cmd) {
        Some(hint) => err.wrap_err(hint),
        None => err,
    }
}

/// `manual_cmd` without its elevator, for running as root. run0's `--setenv`
/// options become the `env` prefix a root shell understands.
fn root_fallback(manual_cmd: &str, elevator: &str) -> String {
    // keep the command untouched if it does not parse as shell words
    let Ok(mut words) = shell_words::split(manual_cmd) else {
        return manual_cmd.to_string();
    };
    if words.first().is_some_and(|word| word == elevator) {
        words.remove(0);
    }
    let split = words
        .iter()
        .position(|w| !w.starts_with("--setenv="))
        .unwrap_or(words.len());
    let (envs, tail) = words.split_at(split);
    let tail = join_quoted(tail);
    if envs.is_empty() {
        tail
    } else {
        let envs = envs.iter().map(|w| w.trim_start_matches("--setenv="));
        format!("env {} {tail}", join_quoted(&envs.collect::<Vec<_>>()))
    }
}

/// Verify that the elevation command mise is configured to use can run
/// without violating mise's elevation policy or hanging without a TTY.
pub fn ensure_elevation_available(manual_cmd: &str) -> Result<()> {
    if elevation_disabled() {
        return Ok(());
    }
    let elevator = elevator();
    check_elevation(
        &elevator,
        &format!("Run manually:\n  {manual_cmd}"),
        &format!("Run as root:\n  {}", root_fallback(manual_cmd, &elevator)),
        true,
    )
}

/// Like [`ensure_elevation_available`] for a subprocess that calls `sudo`
/// itself and never sees `system_packages.elevate_with`, such as an AUR
/// helper. Only `sudo` is checked, because only `sudo` will be used.
pub fn ensure_sudo_available(manual_cmd: &str) -> Result<()> {
    check_elevation(
        "sudo",
        &format!("Run manually:\n  {manual_cmd}"),
        &format!("Run as root:\n  {manual_cmd}"),
        // the AUR helper is given `--sudoflags -n` under `prompt = false`
        true,
    )
}

/// Before anything changes, make sure mise's privileged helper will run, by
/// running it, `program args...`, with `input`, which must be a payload that
/// changes nothing (an empty plan). The elevator's policy for that very
/// command then decides whether a password is needed and whether the helper
/// is allowed. sudo caches the credentials for the real run; doas without
/// `persist` and run0 ask again then.
pub fn ensure_helper_elevation_available(
    program: &str,
    args: &[String],
    input: &[u8],
) -> Result<()> {
    if runs_unelevated() {
        return Ok(());
    }
    run_with_input(program, args, input)
}

/// Like [`ensure_elevation_available`] for helpers that read their payload
/// from stdin. The helper cannot be run on its own, so the hint is to rerun
/// the mise command that needs it as root instead of printing its argv.
fn ensure_stdin_elevation_available() -> Result<()> {
    const HINT: &str = "Re-run this mise command as root. The privileged helper \
        receives its plan on stdin, so it cannot be run by itself.";
    if elevation_disabled() {
        return Ok(());
    }
    check_elevation(&elevator(), HINT, HINT, true)
}

/// `command_runs_no_prompt` is whether mise builds the elevated command itself, so that
/// `prompt = false` puts `-n` on it and the `sudo -n true` probe is not needed.
fn check_elevation(
    elevator: &str,
    manual_hint: &str,
    root_hint: &str,
    command_runs_no_prompt: bool,
) -> Result<()> {
    if is_root() {
        return Ok(());
    }
    if !Settings::get().system_packages.sudo {
        bail!("not running as root and system_packages.sudo is disabled. {manual_hint}");
    }
    if mise_util::file::which(elevator).is_none() {
        bail!("{elevator} not found. {root_hint}");
    }
    if !attended() {
        let ok = if is_sudo(elevator) {
            // `-A` is added to the command itself; the helper answers there
            askpass_configured()
                // with `prompt = false` or inside `without_prompt` the command itself runs
                // under `-n` and says whether it needs a password; a rule may allow it
                // without allowing `true`
                || (command_runs_no_prompt
                    && (mise_util::env::prompts_disabled()
                        || NO_PROMPT_SCOPES.load(std::sync::atomic::Ordering::Relaxed) > 0))
                || Command::new(elevator)
                    .args(["-n", "true"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|status| status.success())
                    .unwrap_or(false)
        } else {
            // doas and run0 get a no-prompt flag on the real command instead
            noninteractive_flag(elevator).is_some()
        };
        if !ok {
            bail!("{elevator} requires a password but no TTY is available. {manual_hint}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_fallback_turns_run0_setenv_into_env() {
        assert_eq!(
            root_fallback(
                "run0 --setenv=A=1 --setenv=B=2 apt-get -y install x",
                "run0"
            ),
            "env A=1 B=2 apt-get -y install x"
        );
        assert_eq!(
            root_fallback("sudo env A=1 apt-get update", "sudo"),
            "env A=1 apt-get update"
        );
        assert_eq!(
            root_fallback("mise install --system", "sudo"),
            "mise install --system"
        );
    }

    #[test]
    fn secrets_are_named_and_not_written_on_the_elevated_command_line() {
        let argv = |elevator: &str, names: &[&str]| {
            let command = ["-n", "docker", "compose"].map(str::to_string);
            let argv = std::iter::once(elevator.to_string()).chain(command);
            argv_keeping_env(elevator, argv.collect(), names).map(|argv| argv.join(" "))
        };
        assert_eq!(
            argv("/usr/bin/sudo", &["ONE", "TWO"]).unwrap(),
            "/usr/bin/sudo --preserve-env=ONE,TWO -n docker compose"
        );
        assert_eq!(
            argv("run0", &["ONE", "TWO"]).unwrap(),
            "run0 --setenv=ONE --setenv=TWO -n docker compose"
        );
        assert!(argv("doas", &["ONE"]).is_err());
        assert_eq!(argv("doas", &[]).unwrap(), "doas -n docker compose");
    }

    #[cfg(unix)]
    #[test]
    fn private_env_reaches_the_command_and_not_its_arguments() {
        let value = "it's \"$HOME\" {a,b}\nsecond line";
        let envs = [
            ("MISE_TEST_PRIVATE".to_string(), value.to_string()),
            ("__mise_env".to_string(), "kept".to_string()),
        ];
        let args = private_env_args(
            "sh",
            &[
                "-c".to_string(),
                r#"printf '%s|%s|%s' "$MISE_TEST_PRIVATE" "$__mise_env" "$1"; cat"#.to_string(),
                "sh".to_string(),
                "an arg".to_string(),
            ],
        );
        assert!(!args.iter().any(|arg| arg.contains("second line")));
        let mut child = Command::new("sh")
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(export_lines(&envs).as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("{value}|kept|an arg")
        );
    }

    #[test]
    fn recognizes_password_refusals() {
        assert!(is_password_refusal("sudo: a password is required\n"));
        assert!(is_password_refusal("doas: Authentication required\n"));
        assert!(is_password_refusal(
            "Interactive authentication required.\n"
        ));
        assert!(is_password_refusal("doas: Operation not permitted\n"));
        assert!(is_password_refusal(
            "Sorry, user me is not allowed to execute '/usr/bin/mise' as root on box.\n"
        ));
        assert!(is_password_refusal(
            "sudo: me is not in the sudoers file.\n"
        ));
        assert!(is_password_refusal("me is not in the sudoers file.\n"));
        assert!(is_password_refusal(
            "sudo: me is not allowed to run sudo on box.\n"
        ));
        assert!(is_password_refusal(
            "sudo: sorry, you must have a tty to run sudo\n"
        ));
        assert!(!is_password_refusal(
            "mise ERROR failed to inspect /etc/x\n"
        ));
        assert!(!is_password_refusal(
            "mise ERROR /etc/x: Operation not permitted (os error 1)\n"
        ));
    }

    #[test]
    fn noninteractive_flag_knows_each_elevator() {
        assert_eq!(noninteractive_flag("/usr/bin/doas"), Some("-n"));
        assert_eq!(noninteractive_flag("run0"), Some("--no-ask-password"));
        assert_eq!(noninteractive_flag("sudo"), None);
        assert_eq!(noninteractive_flag("pkexec"), None);
        assert!(is_sudo("/usr/bin/sudo"));
        assert!(!is_sudo("run0"));
    }

    fn unprompted_chsh(sudo: &str, askpass: bool) -> UnpromptedCommand {
        UnpromptedCommand {
            sudo: sudo.to_string(),
            askpass,
            program: "chsh".to_string(),
            args: ["-s", "/usr/bin/zsh", "alice"].map(str::to_string).to_vec(),
        }
    }

    #[test]
    fn unprompted_argv_puts_the_flag_before_the_command() {
        assert_eq!(
            unprompted_chsh("sudo", false).argv(),
            ["sudo", "-n", "chsh", "-s", "/usr/bin/zsh", "alice"]
        );
        assert_eq!(
            unprompted_chsh("/usr/bin/sudo", true).argv(),
            ["/usr/bin/sudo", "-A", "chsh", "-s", "/usr/bin/zsh", "alice"]
        );
    }

    #[test]
    fn askpass_is_expected_to_run_without_asking_sudo() {
        // a sudo that cannot be started would say no
        assert!(unprompted_chsh("/nonexistent/sudo", true).expected_to_run());
        assert!(!unprompted_chsh("/nonexistent/sudo", false).expected_to_run());
    }

    /// Writes a stand-in for sudo and returns its directory and path.
    #[cfg(unix)]
    fn fake_sudo(name: &str, script: &str) -> (std::path::PathBuf, String) {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mise-sudo-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sudo = dir.join("sudo");
        std::fs::write(&sudo, format!("#!/bin/sh\n{script}")).unwrap();
        std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = sudo.to_string_lossy().to_string();
        (dir, path)
    }

    /// The list check passes only for `chsh`, and a run refuses the way
    /// `sudo -n` does.
    #[cfg(unix)]
    #[test]
    fn policy_check_asks_about_the_command_itself_and_a_refusal_is_returned() {
        let (dir, sudo) = fake_sudo(
            "listed",
            "if [ \"$1 $2\" = '-n -l' ]; then [ \"$3\" = chsh ]; exit; fi\n\
             echo \"sudo: a password is required (LC_ALL=$LC_ALL)\" >&2\nexit 1\n",
        );
        let args = ["-s", "/usr/bin/zsh", "alice"].map(str::to_string);
        assert!(policy_allows(&sudo, "chsh", &args));
        assert!(!policy_allows(&sudo, "true", &[]));
        assert!(!policy_allows("/nonexistent/sudo", "chsh", &args));

        let command = unprompted_chsh(&sudo, false);
        assert!(command.expected_to_run());
        let output = command.run().unwrap();
        assert!(!output.status.success());
        assert_eq!(output.stderr, "sudo: a password is required (LC_ALL=C)\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `listpw=always`: listing needs a password although a `NOPASSWD` rule
    /// lets sudo run the command. The check says no and the run works.
    #[cfg(unix)]
    #[test]
    fn a_command_the_policy_check_refuses_can_still_run() {
        let (dir, sudo) = fake_sudo(
            "unlisted",
            "if [ \"$1 $2\" = '-n -l' ]; then echo 'sudo: a password is required' >&2; exit 1; fi\n\
             [ \"$1 $2\" = '-n chsh' ]\n",
        );
        let command = unprompted_chsh(&sudo, false);
        assert!(!command.expected_to_run());
        let output = command.run().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stderr, "");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn run_captured_keeps_a_refusal_for_the_error() {
        let sh = |script: &str| {
            let argv = ["sh", "-c", script].map(str::to_string);
            // larger than a pipe, so a command that never reads it shows up
            run_captured(&argv, &vec![b'x'; 1 << 20])
        };
        sh("cat >/dev/null").unwrap();
        let error = sh("echo 'sudo: a password is required' >&2; exit 1").unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("exit status: 1"), "{error}");
        assert!(error.contains("sudo: a password is required"), "{error}");
    }

    /// Each elevated helper binds the guard for the rest of its body, so the
    /// renderer stays suspended until the child exits rather than only while
    /// the guard is constructed. Nested acquisitions — a `with_sudo_fallback`
    /// retry inside a flight step — must not resume it early either.
    #[test]
    fn pause_progress_for_child_suspends_until_every_guard_drops() {
        let _serial = crate::multi_progress_report::PAUSE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let report = MultiProgressReport::get();
        let baseline = report.progress_suspension_depth();

        let outer = pause_progress_for_child();
        assert!(outer.is_some(), "a live report must hand back a guard");
        assert_eq!(report.progress_suspension_depth(), baseline + 1);

        let inner = pause_progress_for_child();
        assert_eq!(report.progress_suspension_depth(), baseline + 2);

        drop(inner);
        assert_eq!(
            report.progress_suspension_depth(),
            baseline + 1,
            "the outer child still owns the terminal"
        );

        drop(outer);
        assert_eq!(report.progress_suspension_depth(), baseline);
    }

    #[cfg(unix)]
    #[test]
    fn run_output_quietly_turns_password_refusal_into_password_required() {
        let (dir, sudo) = fake_sudo(
            "quiet-output",
            "case \"$1\" in\n\
               refuse) echo \"sudo: a password is required (LC_ALL=$LC_ALL)\" >&2; exit 1 ;;\n\
               missing) exit 3 ;;\n\
               ok) echo 'hello' ;;\n\
             esac\n",
        );
        let err = run_output_quietly(&[sudo.clone(), "refuse".to_string()], &[], true).unwrap_err();
        assert!(err.is::<PasswordRequired>(), "unexpected error: {err:#}");

        let missing =
            run_output_quietly(&[sudo.clone(), "missing".to_string()], &[], true).unwrap();
        assert_eq!(missing.status.code(), Some(3));

        let ok = run_output_quietly(&[sudo, "ok".to_string()], &[], true).unwrap();
        assert!(ok.status.success());
        assert_eq!(String::from_utf8_lossy(&ok.stdout), "hello\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn without_prompt_forces_noninteractive_flag_without_askpass() {
        let args = ["-c", "true"].map(str::to_string);
        let argv = without_prompt(|| {
            assert!(prompts_disabled());
            build_argv_with_elevator("sudo", "sh", &args, &[], !attended() || prompts_disabled())
        });
        assert_eq!(argv, ["sudo", "-n", "sh", "-c", "true"]);
    }
}
