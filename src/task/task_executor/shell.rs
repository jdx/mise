use crate::config::{Config, Settings, SettingsExt};
#[cfg(windows)]
use crate::file::display_path;
use crate::file::{can_execute_directly, strip_utf8_bom};
use crate::task::Task;
#[cfg(windows)]
use eyre::Context;
use eyre::{Result, bail, eyre};
#[cfg(windows)]
use indoc::formatdoc;
use itertools::Itertools;
use std::iter::once;
use std::path::Path;

use super::TaskExecutor;

/// Build the single-line command shown in a task's header (the `$ ...` line).
///
/// Skips leading shebang/blank/`set ...` boilerplate so the first real command is
/// shown, and joins backslash-continued lines into one logical line. Without the
/// join, a command wrapped across physical lines would display only its first line
/// ending in `\`, and any extra CLI args would be glued onto that dangling
/// backslash (e.g. `$ echo foo \ --bar`). Returns the whole script if it contains
/// only boilerplate.
///
/// A trailing backslash with no following line is left untouched, so a literal
/// trailing backslash that is data rather than a continuation (e.g. a Windows path
/// like `echo C:\tmp\`) is shown as-is. The remaining ambiguity — a literal `\` at
/// the end of a line that *is* followed by another line — is still treated as a
/// continuation, which is acceptable for a display-only string.
pub(super) fn display_first_command(script: &str) -> String {
    let mut lines = script.lines();
    let Some(first) = lines.find(|line| {
        let t = line.trim_start();
        !t.is_empty() && !t.starts_with("#!") && t != "set" && !t.starts_with("set ")
    }) else {
        return script.to_string();
    };
    let mut cmd = first.to_string();
    while cmd.trim_end().ends_with('\\') {
        let Some(next) = lines.next() else {
            // Trailing backslash with no continuation line: keep it (literal data).
            break;
        };
        let truncated = cmd.trim_end();
        let base = truncated[..truncated.len() - 1].trim_end().to_string();
        let next = next.trim();
        cmd = if base.is_empty() || next.is_empty() {
            format!("{base}{next}")
        } else {
            format!("{base} {next}")
        };
    }
    cmd
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
enum InlineArgsStyle {
    PosixCommandText,
    /// fish takes its arguments in the command text as the POSIX shells do, but not their
    /// quoting: inside `'...'` it reads `\'` as a quote and `\\` as a backslash. POSIX quoting
    /// writes a `'` as `'\''` and copies a backslash through, so an argument holding `\'` would
    /// end its own string there and the rest of it would run as commands.
    FishCommandText,
    /// mise's built-in shell takes its arguments in the command text, but reads no `\'` outside
    /// quotes, which is how POSIX quoting writes a `'`.
    BuiltinShellText,
    CmdCommandText,
    SeparateArgv,
    /// An `env` wrapper whose program mise cannot tell, or one that starts cmd, whose quoting is
    /// for a command line mise hands cmd itself. The shell may read any quoting, so only
    /// arguments that no shell quotes go in, as they are.
    Unknown,
}

/// Whether the shell mise is about to spawn cannot use `dir` as its working directory.
///
/// cmd.exe refuses a UNC working directory. It says so on stderr, starts in `C:\Windows` instead,
/// and carries on — so the task runs somewhere the user never asked for while mise reports success.
/// Reuses [`crate::path::is_cmd_shell_program`] and [`crate::file::is_unc_path`]; both already know
/// the shapes involved, including `cmd`/`cmd.exe`/`CMD.EXE` and the verbatim `\\?\UNC\` form.
#[cfg(windows)]
pub(super) fn cmd_shell_cannot_use_dir(program: &str, dir: &Path) -> bool {
    crate::path::is_cmd_shell_program(Path::new(program)) && crate::file::is_unc_path(dir)
}

/// What to say when it cannot. Names both ways out, because neither setting is guessable.
#[cfg(windows)]
pub(super) fn unc_working_dir_error(dir: &Path) -> String {
    formatdoc! {r#"
        cmd.exe cannot use a UNC path as a working directory

          working directory: {dir}

        It would start in C:\Windows instead and run the command there, so mise stops rather
        than running it somewhere you did not ask for.

        Use a shell that accepts UNC paths, either for this task:

          shell = "pwsh -c"

        or for every task:

          mise settings windows_default_inline_shell_args="pwsh -c"

        A file task takes its shell from windows_default_file_shell_args instead."#,
        dir = display_path(dir),
    }
}

fn inline_args_style(program: &str, shell_args: &[String]) -> InlineArgsStyle {
    inline_args_style_on(program, shell_args, cfg!(windows))
}

/// [`inline_args_style`] on Windows or elsewhere, so that the Windows rules are tested anywhere.
fn inline_args_style_on(program: &str, shell_args: &[String], windows: bool) -> InlineArgsStyle {
    if !crate::task::task_script_parser::is_env(program) {
        return launched_shell_args_style(program, shell_args, windows);
    }
    // mise starts `env`, and the program `env` starts reads the arguments, so they are quoted for
    // that program, as the template functions quote theirs.
    let shell = once(program.to_string())
        .chain(shell_args.iter().cloned())
        .collect_vec();
    let Some(command) = crate::task::task_script_parser::resolve_env(
        &shell,
        crate::task::task_script_parser::EnvWords::Separate,
    ) else {
        return InlineArgsStyle::Unknown;
    };
    let Some((program, shell_args)) = command.split_first() else {
        return InlineArgsStyle::Unknown;
    };
    match launched_shell_args_style(program, shell_args, windows) {
        // cmd's rules shape the command line mise hands cmd itself, which `env` would get.
        InlineArgsStyle::CmdCommandText => InlineArgsStyle::Unknown,
        style => style,
    }
}

/// The style for `program` when mise starts it itself.
fn launched_shell_args_style(
    program: &str,
    shell_args: &[String],
    windows: bool,
) -> InlineArgsStyle {
    // The built-in shell reads its arguments from the command text on every platform.
    if crate::task::builtin_shell::is_builtin_shell(program, shell_args) {
        return InlineArgsStyle::BuiltinShellText;
    }
    if crate::path::program_stem(Path::new(program)).as_deref() == Some("fish") {
        return InlineArgsStyle::FishCommandText;
    }
    if windows {
        let runs_command = shell_args
            .iter()
            .any(|f| f.eq_ignore_ascii_case("/c") || f.eq_ignore_ascii_case("/k"));
        if crate::path::is_cmd_shell_program(Path::new(program)) && runs_command {
            return InlineArgsStyle::CmdCommandText;
        }
        if !crate::path::is_posix_shell_program(Path::new(program)) {
            return InlineArgsStyle::SeparateArgv;
        }
    }
    InlineArgsStyle::PosixCommandText
}

/// `script` with `args` appended for `style`. `None` when the style is
/// [`InlineArgsStyle::Unknown`] and an argument needs quoting in some shell.
fn append_inline_args(script: &str, args: &[String], style: InlineArgsStyle) -> Option<String> {
    let args = match style {
        InlineArgsStyle::PosixCommandText => shell_words::join(args),
        InlineArgsStyle::FishCommandText => args
            .iter()
            .map(|arg| crate::shell::fish_escape(arg.into()))
            .join(" "),
        InlineArgsStyle::BuiltinShellText => crate::task::builtin_shell::join_args(args),
        InlineArgsStyle::CmdCommandText => args
            .iter()
            .map(|arg| crate::path::escape_arg_for_cmd_line(arg))
            .join(" "),
        InlineArgsStyle::SeparateArgv => return Some(script.to_string()),
        InlineArgsStyle::Unknown => {
            if !args
                .iter()
                .all(|arg| crate::task::task_script_parser::no_shell_quotes(arg))
            {
                return None;
            }
            args.join(" ")
        }
    };
    Some(match (script.is_empty(), args.is_empty()) {
        (true, true) => String::new(),
        (true, false) => args,
        (false, true) => script.to_string(),
        (false, false) => format!("{script} {args}"),
    })
}

/// The refusal of a task's arguments when mise cannot tell which shell reads them.
fn unknown_inline_shell_error(task: &Task, shell: &[String]) -> eyre::Report {
    eyre!(
        "task {}: mise cannot tell which program its shell `{}` starts, so it cannot quote the \
         task's arguments for it. Name the program after `env` and its options, for example \
         `env bash -c`.",
        task.name,
        shell.join(" "),
    )
}

/// Refuse an argument whose `"` or `%` cmd might read as syntax because it lands on a side of a
/// pipe. See [`crate::path::cmd_arg_unsafe_in_pipe`].
fn check_cmd_pipe_args(task: &Task, script: &str, args: &[String]) -> Result<()> {
    if crate::path::cmd_arg_unsafe_in_pipe(script, args).is_some() {
        bail!(
            "task {}: an argument contains `\"` or `%` and would land on a side of a pipe in \
             cmd.exe, which cmd may parse a second time, so mise cannot escape it safely. Move \
             the pipe into a script file, or use another shell, for example \
             `shell = \"pwsh -c\"`.",
            task.name,
        );
    }
    Ok(())
}

/// Determine the shell from a file's extension.
/// e.g. `.ps1` → `["pwsh", "-File"]`
///
/// This covers exactly the extensions [`crate::file::can_execute_directly`] rejects as
/// interpreter-only, so every file the spawn predicate turns down has an explicit
/// interpreter here rather than falling through to `windows_default_file_shell_args`.
///
/// `.vbs` names `cscript`, the *console* script host, instead of letting `cmd /c` resolve
/// the file association: the registered handler is whichever host the machine has, and
/// `wscript` — the Windows-based host — writes its output to message boxes rather than the
/// pipes mise reads. Naming the console host keeps task output capturable, the same reason
/// `.ps1` names `pwsh -File`. `//nologo` keeps the banner out of the task's output.
///
/// That arm is `cfg(windows)`-only because `cscript` does not exist elsewhere, and this
/// function is not gated — selecting it on unix would replace the configured default file
/// shell with a program that cannot be found. `.ps1` needs no gate: `pwsh` is
/// cross-platform, which is why that arm predates this and was never gated.
///
/// Matched case-insensitively because `can_execute_directly` is, so `TASK.PS1` cannot be
/// rejected there and then miss its interpreter here.
fn shell_from_extension(path: &Path) -> Option<Vec<String>> {
    match path.extension()?.to_str()?.to_lowercase().as_str() {
        "ps1" => Some(vec!["pwsh".to_string(), "-File".to_string()]),
        #[cfg(windows)]
        "vbs" => Some(vec!["cscript".to_string(), "//nologo".to_string()]),
        _ => None,
    }
}

/// The shell an inline script runs under when its task sets no `shell`: `mise run --shell`,
/// else the default inline shell setting.
pub(in crate::task) fn inline_shell(run_shell: Option<&str>) -> Result<Vec<String>> {
    match run_shell {
        Some(shell) => {
            let mut shell = crate::path::split_shell_command(shell)?;
            Settings::get().maybe_no_profile(&mut shell);
            crate::task::builtin_shell::expand(shell)
        }
        None => Settings::get().default_inline_shell(),
    }
}

/// True when mise hands the file straight to the OS rather than starting a shell for it,
/// in which case no shell resolution happens and nothing below applies.
pub(super) fn runs_without_a_shell(file: &Path) -> bool {
    !Settings::get().use_file_shell_for_executable_tasks && can_execute_directly(file)
}

/// The shell a file task runs under, in precedence order: the task's explicit `shell`,
/// then the shebang, then the extension, then the default file shell.
///
/// Called once per run, before the command line is assembled, and the answer is then used
/// for both [`ps1_shim`] and [`TaskExecutor::get_file_program_and_args`] — asking a second
/// time from a shim copy would not give the same answer.
pub(super) fn file_task_shell(file: &Path, task: &Task) -> Result<Vec<String>> {
    Ok(task
        .shell()?
        .or_else(|| shell_from_shebang(file))
        .or_else(|| shell_from_extension(file))
        .unwrap_or(Settings::get().default_file_shell()?))
}

/// A `.ps1`-named copy of `file`, for the one case where PowerShell will not run the
/// original: on **Windows**, `pwsh` rejects a script whose name does not end in `.ps1`.
///
/// The Linux and macOS builds have no such rule — measured on the same pwsh 7.6.5, an
/// extensionless script runs there and is refused here — so `#!/usr/bin/env pwsh`, the
/// shape the file-task docs show, worked everywhere except Windows. Windows has no kernel
/// shebang either, so mise is the one starting the interpreter and the one that has to
/// hand it a name it will accept.
///
/// The copy lives exactly as long as the returned [`tempfile::TempPath`], which deletes it
/// on drop — the caller has to hold it across the spawn. `None` means the original is
/// runnable as it stands, which is every case off Windows.
///
/// The script sees the copy's path in `$PSCommandPath`/`$PSScriptRoot`. `$args` and the
/// working directory are unaffected.
pub(super) fn ps1_shim(file: &Path, shell: &[String]) -> Result<Option<tempfile::TempPath>> {
    #[cfg(windows)]
    {
        if needs_ps1_shim(file, shell) {
            let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("task");
            let path = tempfile::Builder::new()
                .prefix(&format!("mise-task-{stem}-"))
                .suffix(".ps1")
                .tempfile()?
                .into_temp_path();
            // Overwrites the empty file `tempfile()` just created under a name nothing
            // else can have claimed, rather than picking a name and hoping.
            std::fs::copy(file, &path)
                .wrap_err_with(|| format!("failed to stage {} for pwsh", display_path(file)))?;
            return Ok(Some(path));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (file, shell);
    }
    Ok(None)
}

/// Whether [`ps1_shim`] applies: PowerShell is going to resolve this path as a script, and
/// the name would make it refuse.
///
/// The shell's mode does not enter into it. `-File` opens the path; `-Command` resolves it
/// as a command — and PowerShell's *command* resolution asks for `.ps1` just as its `-File`
/// handling does, so an extensionless task under `shell = "pwsh -c"` exits 0 having quietly
/// done nothing. Both readings are fixed by giving it a name pwsh will take.
///
/// A name the OS itself can start is left alone. PowerShell resolves `foo.cmd` and `foo.exe`
/// as commands and runs them correctly, and renaming one to `.ps1` would instead feed a batch
/// file to the PowerShell parser — which fails *and* still exits 0. That case is reachable
/// through `use_file_shell_for_executable_tasks` with a PowerShell default file shell.
#[cfg(windows)]
fn needs_ps1_shim(file: &Path, shell: &[String]) -> bool {
    let already_runnable = file
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("ps1") || crate::file::os_can_launch_extension(ext)
        });
    !already_runnable
        && shell
            .first()
            .is_some_and(|program| crate::path::is_powershell_program(Path::new(program)))
}

fn task_shell_parts<'a>(shell: &'a [String], shell_kind: &str) -> Result<(&'a str, &'a [String])> {
    shell
        .split_first()
        .map(|(program, args)| (program.as_str(), args))
        .ok_or_else(|| {
            eyre!("{shell_kind} is empty; check task shell, --shell, or default shell settings")
        })
}

/// Read the shebang from a file and parse it into a shell command.
/// e.g. `#!/usr/bin/env bash` → `["bash"]`
/// e.g. `#!/bin/bash` → `["/bin/bash"]`
///
/// A byte-order mark in front of the `#!` is skipped, the same way `crate::file::has_shebang`
/// skips one when deciding the file is a task at all. Without that, a marked script fell through
/// to `default_file_shell` -- `cmd /c` on Windows -- not the interpreter its author named.
fn shell_from_shebang(path: &Path) -> Option<Vec<String>> {
    use std::io::{BufRead, BufReader};
    let f = std::fs::File::open(path).ok()?;
    let mut reader = BufReader::new(f);
    let mut first_line = String::new();
    reader.read_line(&mut first_line).ok()?;
    let shebang = strip_utf8_bom(&first_line).strip_prefix("#!")?;
    let shebang = shebang.strip_prefix("/usr/bin/env -S").unwrap_or(shebang);
    let shebang = shebang.strip_prefix("/usr/bin/env").unwrap_or(shebang);
    let mut parts = shebang.split_whitespace();
    let shell = parts.next()?;
    // On Windows, convert unix paths like /bin/bash to just the binary name
    let shell = if cfg!(windows) {
        shell.rsplit('/').next().unwrap_or(shell)
    } else {
        shell
    };
    let args: Vec<String> = parts.map(|s| s.to_string()).collect();
    Some(once(shell.to_string()).chain(args).collect())
}

impl TaskExecutor {
    /// Build the script text represented by the task command header.
    ///
    /// Inline task arguments follow the same shell-specific strategy used for
    /// execution before the first command is selected for display. Shebang tasks
    /// receive arguments as script argv instead, so attaching them to a command in
    /// the script would be misleading.
    pub(super) fn display_script_with_args(
        &self,
        script: &str,
        args: &[String],
        task: &Task,
        config: &Config,
    ) -> Result<String> {
        if script.starts_with("#!") || args.is_empty() {
            return Ok(script.to_string());
        }
        let shell = task.shell()?.unwrap_or(self.clone_default_inline_shell()?);
        let (program, shell_args) = task_shell_parts(&shell, "inline shell")?;
        let style = inline_args_style(program, shell_args);
        // Whether the arguments can go in at all is decided on what the task receives.
        append_inline_args(script, args, style)
            .ok_or_else(|| unknown_inline_shell_error(task, &shell))?;
        if style == InlineArgsStyle::CmdCommandText {
            check_cmd_pipe_args(task, script, args)?;
        }
        // Each argument is redacted before it is quoted for the shell: quoting can change a
        // secret's text (cmd escapes `%` as `^%`), and the redactor matches the text as given.
        // A redacted argument may itself need quoting the style refuses; it is only shown.
        let redacted = args.iter().map(|arg| config.redact(arg)).collect_vec();
        Ok(append_inline_args(script, &redacted, style)
            .unwrap_or_else(|| format!("{script} {}", redacted.join(" "))))
    }

    /// Assemble `(program, args)` for running `file` under an already-resolved `shell`.
    ///
    /// The shell arrives resolved rather than being worked out here, because `file` may be a
    /// [`ps1_shim`] copy: resolving from the copy would let [`shell_from_extension`] answer
    /// `pwsh -File` where the original had taken its shell from somewhere else.
    pub(super) fn get_file_program_and_args(
        &self,
        file: &Path,
        shell: &[String],
        args: &[String],
    ) -> Result<(String, Vec<String>)> {
        let mut shell = shell.to_vec();
        Settings::get().maybe_no_profile(&mut shell);
        let (program, _) = task_shell_parts(&shell, "file shell")?;
        let program = program.to_string();
        trace!("using shell: {}", shell.join(" "));
        let mut full_args = shell;
        // The built-in shell reads a task file given on its own, without the `-c` that its
        // inline form takes.
        crate::task::builtin_shell::file_args(&mut full_args);
        // What follows a `-c` is a command string, so the script path alone would *be* the
        // command and the task's arguments would land on `$0` onward. The payload restores the
        // shape the rest of this function assumes: a program, then its arguments. Only an exact
        // `-c` is recognised — a combined `-ec` keeps the old behaviour rather than guessing.
        if let Some(payload) = crate::path::command_mode_script_payload(Path::new(&program))
            && let Some(i) = full_args.iter().position(|arg| arg == "-c")
        {
            full_args.insert(i + 1, payload.to_string());
        }
        full_args.push(file.display().to_string());
        if !args.is_empty() {
            full_args.extend(args.iter().cloned());
        }
        Ok((program, full_args[1..].to_vec()))
    }

    /// Build the `(program, args, cmd_verbatim)` for an inline script. When
    /// `cmd_verbatim` is true (Windows + a `cmd.exe` inline shell), `args` are
    /// already wrapped for cmd and must be appended to the command line
    /// verbatim (via `CmdLineRunner::raw_arg`) rather than through std's
    /// MSVCRT-style quoting — see the windows branch below and discussion #9355.
    pub(super) fn get_cmd_program_and_args(
        &self,
        script: &str,
        task: &Task,
        args: &[String],
    ) -> Result<(String, Vec<String>, bool)> {
        let shell = task.shell()?.unwrap_or(self.clone_default_inline_shell()?);
        let (program, shell_args) = task_shell_parts(&shell, "inline shell")?;
        trace!("using shell: {}", shell.join(" "));
        let mut full_args = shell.clone();
        let style = inline_args_style(program, shell_args);

        #[cfg(windows)]
        {
            // When the inline shell is cmd.exe, hand the script to cmd verbatim
            // instead of letting std::process::Command apply MSVCRT-style
            // quoting. std would wrap the script in quotes and escape any inner
            // `"` as `\"`, but cmd.exe does not understand that escaping, so
            // commands like `python -c "import x"` get mangled (the child sees
            // `\"import`). We assemble the whole command into one body, wrap it
            // in a single outer quote pair, and use `/s` so cmd strips exactly
            // that pair and runs the rest — inner quotes included — verbatim.
            // See discussion #9355.
            match style {
                InlineArgsStyle::CmdCommandText => {
                    check_cmd_pipe_args(task, script, args)?;
                    let cmd_args = crate::path::cmd_verbatim_args(shell_args, script, args);
                    return Ok((program.to_string(), cmd_args, true));
                }
                InlineArgsStyle::SeparateArgv => {
                    // Non-POSIX, non-cmd shells (e.g. `pwsh -Command`) use a
                    // different quoting convention than `shell_words` (which is
                    // POSIX), so keep passing forwarded args as separate argv.
                    full_args.push(script.to_string());
                    full_args.extend(args.iter().cloned());
                    return Ok((program.to_string(), full_args[1..].to_vec(), false));
                }
                InlineArgsStyle::PosixCommandText
                | InlineArgsStyle::FishCommandText
                | InlineArgsStyle::BuiltinShellText
                | InlineArgsStyle::Unknown => {}
            }
        }

        // Shared (Unix, and Windows POSIX shells like `bash -c`): append the
        // forwarded args to the command string so they reach an inline `-c` shell
        // as part of the command — the documented behavior for inline TOML
        // scripts — rather than as positional parameters. Passing them as separate
        // argv to `bash -c` on Windows shifted the user's first arg into `$0`.
        // See #9355. The args are quoted for the shell that reads them, by the same
        // code that builds the command mise shows.
        let script = append_inline_args(script, args, style)
            .ok_or_else(|| unknown_inline_shell_error(task, &shell))?;
        full_args.push(script);
        Ok((program.to_string(), full_args[1..].to_vec(), false))
    }

    pub(super) fn implicit_inline_shell(&self, task: &Task) -> bool {
        task.shell.is_none() && self.shell.is_none() && Settings::get().implicit_inline_shell()
    }

    fn clone_default_inline_shell(&self) -> Result<Vec<String>> {
        inline_shell(self.shell.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use std::path::PathBuf;

    /// Not gated on Windows: the mark reaches a shared repository from any platform, and the
    /// fallback it caused -- `default_file_shell` instead of the named interpreter -- is wrong
    /// everywhere, just most visible where that default is `cmd /c`.
    #[test]
    fn shell_from_shebang_looks_past_a_utf8_bom() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let path = tmp.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        const SCRIPT: &[u8] = b"#!/usr/bin/env bash\necho hi\n";
        let mut marked = b"\xef\xbb\xbf".to_vec();
        marked.extend_from_slice(SCRIPT);

        let expected = Some(vec!["bash".to_string()]);
        assert_eq!(shell_from_shebang(&write("bom", &marked)), expected);
        // Control: the unmarked twin resolves the same way, so the mark was the only difference.
        assert_eq!(shell_from_shebang(&write("plain", SCRIPT)), expected);
        // A file with no shebang still yields nothing, so callers keep falling back as before.
        assert_eq!(shell_from_shebang(&write("none", b"echo hi\n")), None);
    }

    #[test]
    #[cfg(windows)]
    fn test_shell_from_extension_has_a_mapping_for_every_interpreter_only_extension() {
        // The invariant, enforced rather than merely documented: an extension that
        // `file::can_execute_directly` rejects as interpreter-only must be named in
        // `shell_from_extension`, or the task silently falls through to
        // `windows_default_file_shell_args` — and for .vbs that means whichever script host
        // the machine's file association points at, where `wscript` writes to message boxes
        // instead of the pipes mise reads.
        //
        // Derived from the setting rather than from a hand-kept list of interpreter-only
        // extensions, so that adding one to the shipped default without a mapping here is caught
        // too. `shell_from_extension` cannot do the check itself: it is not cfg(windows)-gated
        // while `os_can_launch_extension` is.
        let needs_interpreter: Vec<String> = Settings::get()
            .windows_executable_extensions
            .iter()
            .filter(|ext| !crate::file::os_can_launch_extension(ext))
            .cloned()
            .collect();
        // Guards the loop below against passing vacuously if the two lists ever stop overlapping.
        assert!(
            !needs_interpreter.is_empty(),
            "expected the default windows_executable_extensions to include extensions the OS \
             cannot launch (ps1, vbs)"
        );
        for ext in needs_interpreter {
            let path = PathBuf::from(format!("task.{ext}"));
            assert!(
                shell_from_extension(&path).is_some(),
                "{ext} is executable per settings but the OS cannot launch it, and it has no \
                 interpreter mapping"
            );
        }
        // The console host specifically, and case-insensitively.
        for name in ["task.vbs", "task.VBS"] {
            assert_eq!(
                shell_from_extension(Path::new(name)),
                Some(vec!["cscript".to_string(), "//nologo".to_string()])
            );
        }
    }

    #[test]
    #[cfg(not(windows))]
    fn test_shell_from_extension_leaves_vbs_to_the_default_shell_off_windows() {
        // `cscript` is Windows-only, so selecting it here would swap the configured default
        // file shell for a program that does not exist. `shell_from_extension` is not
        // cfg-gated, so the arm has to be.
        assert_eq!(shell_from_extension(Path::new("task.vbs")), None);
        assert_eq!(shell_from_extension(Path::new("task.VBS")), None);
    }

    #[test]
    fn test_shell_from_extension_maps_ps1_on_every_platform() {
        // `pwsh` is cross-platform, so this arm is deliberately ungated. Case-insensitive
        // because the predicate that rejects `.ps1` for direct execution is.
        assert_eq!(
            shell_from_extension(Path::new("task.ps1")),
            Some(vec!["pwsh".to_string(), "-File".to_string()])
        );
        assert_eq!(
            shell_from_extension(Path::new("task.PS1")),
            Some(vec!["pwsh".to_string(), "-File".to_string()])
        );
        // Anything else keeps using the configured default file shell.
        assert_eq!(shell_from_extension(Path::new("task.sh")), None);
        assert_eq!(shell_from_extension(Path::new("task")), None);
    }

    #[test]
    fn test_task_shell_parts_errors_on_empty_shell() {
        let shell = Vec::new();
        let err = task_shell_parts(&shell, "inline shell").unwrap_err();
        assert!(err.to_string().contains("inline shell is empty"));
    }

    #[test]
    fn test_task_shell_parts_splits_program_and_args() {
        let shell = vec!["cmd".to_string(), "/c".to_string()];
        let (program, args) = task_shell_parts(&shell, "inline shell").unwrap();
        assert_eq!(program, "cmd");
        assert_eq!(args, &["/c"]);
    }

    #[test]
    fn test_display_first_command_plain() {
        assert_eq!(display_first_command("echo hi"), "echo hi");
    }

    #[test]
    fn test_display_first_command_skips_boilerplate() {
        let script = "#!/usr/bin/env bash\nset -Eeuo pipefail\necho hi";
        assert_eq!(display_first_command(script), "echo hi");
    }

    #[test]
    fn test_display_first_command_joins_continuations() {
        let script = "echo long_command \\\n  --option1 value1 \\\n  --option2";
        assert_eq!(
            display_first_command(script),
            "echo long_command --option1 value1 --option2"
        );
    }

    #[test]
    fn test_display_first_command_joins_continuations_after_boilerplate() {
        let script = "#!/usr/bin/env bash\nset -e\necho foo \\\n  --bar";
        assert_eq!(display_first_command(script), "echo foo --bar");
    }

    #[test]
    fn test_display_first_command_keeps_literal_trailing_backslash() {
        // A trailing backslash with no following line is treated as literal data
        // (it cannot be a continuation), so it is preserved rather than dropped or
        // joined. Only genuine multi-line continuations are merged.
        assert_eq!(display_first_command("echo foo \\"), "echo foo \\");
    }

    #[test]
    fn test_display_first_command_keeps_windows_path_trailing_backslash() {
        // A Windows path ending in a backslash is data, not a line continuation,
        // and must be shown verbatim in the header.
        assert_eq!(display_first_command("echo C:\\tmp\\"), "echo C:\\tmp\\");
    }

    #[test]
    fn test_display_first_command_all_boilerplate_returns_script() {
        let script = "#!/usr/bin/env bash\nset -e";
        assert_eq!(display_first_command(script), script);
    }

    #[test]
    fn test_display_first_command_header_has_no_dangling_backslash_with_args() {
        // Reproduces #10083: the joined command plus extra args must not contain
        // the `\ ` sequence that confused the original output.
        let args = ["--extra".to_string(), "args".to_string()];
        let display_script = append_inline_args(
            "echo long_command \\\n  --option1 value1",
            &args,
            InlineArgsStyle::PosixCommandText,
        )
        .unwrap();
        let header = format!("$ {}", display_first_command(&display_script));
        assert_eq!(header, "$ echo long_command --option1 value1 --extra args");
        assert!(!header.contains("\\ "));
    }

    #[test]
    fn test_append_inline_args_uses_posix_quoting() {
        let args = ["a with space".to_string(), "second".to_string()];
        assert_eq!(
            append_inline_args(
                "echo first\necho last",
                &args,
                InlineArgsStyle::PosixCommandText
            )
            .unwrap(),
            "echo first\necho last 'a with space' second"
        );
    }

    #[test]
    fn test_append_inline_args_uses_fish_quoting() {
        // POSIX quoting would write the first of these as `'\'\''; touch injected #'`, which
        // fish reads as the string `''` followed by the command `touch injected`.
        let args = [
            r"\'; touch injected #".to_string(),
            "it's".to_string(),
            r"C:\dir\".to_string(),
            "plain".to_string(),
        ];
        assert_eq!(
            append_inline_args("echo", &args, InlineArgsStyle::FishCommandText).unwrap(),
            r"echo '\\\'; touch injected #' 'it\'s' 'C:\dir\\' plain"
        );
    }

    /// When mise cannot tell which program `env` starts, an argument goes in only if no shell
    /// quotes it, on every OS.
    #[test]
    fn test_append_inline_args_refuses_quoting_for_an_unknown_env_shell() {
        let shell = [
            "--frobnicate".to_string(),
            "fish".to_string(),
            "-c".to_string(),
        ];
        for windows in [false, true] {
            let style = inline_args_style_on("env", &shell, windows);
            assert_eq!(style, InlineArgsStyle::Unknown, "windows: {windows}");
            let payload = [r"\'; touch injected #".to_string()];
            assert_eq!(append_inline_args("echo", &payload, style), None);
            let plain = ["ok".to_string()];
            assert_eq!(
                append_inline_args("echo", &plain, style).as_deref(),
                Some("echo ok")
            );
        }
    }

    #[test]
    fn test_inline_args_style_uses_cmd_rules_only_when_mise_starts_cmd() {
        let flags = ["/d".to_string(), "/s".to_string(), "/c".to_string()];
        assert_eq!(
            inline_args_style_on("cmd.exe", &flags, true),
            InlineArgsStyle::CmdCommandText
        );
        // mise starts `env` here, so a command line shaped for cmd would reach `env`.
        let env_cmd = once("cmd.exe".to_string()).chain(flags).collect_vec();
        assert_eq!(
            inline_args_style_on("env", &env_cmd, true),
            InlineArgsStyle::Unknown
        );
        // `env` passes separate arguments through to the program it starts.
        let env_pwsh = ["pwsh".to_string(), "-Command".to_string()];
        assert_eq!(
            inline_args_style_on("env.exe", &env_pwsh, true),
            InlineArgsStyle::SeparateArgv
        );
        let env_bash = ["bash".to_string(), "-c".to_string()];
        assert_eq!(
            inline_args_style_on("env.exe", &env_bash, true),
            InlineArgsStyle::PosixCommandText
        );
    }

    #[test]
    fn test_inline_args_style_knows_fish_from_the_posix_shells() {
        let flags = ["-c".to_string()];
        for fish in ["fish", "/usr/bin/fish", "/opt/homebrew/bin/fish"] {
            assert_eq!(
                inline_args_style(fish, &flags),
                InlineArgsStyle::FishCommandText
            );
        }
        for posix in ["sh", "bash", "/bin/zsh"] {
            assert_eq!(
                inline_args_style(posix, &flags),
                InlineArgsStyle::PosixCommandText
            );
        }
        // `env` starts the shell that reads the arguments.
        let env_fish = ["-S-i".to_string(), "fish".to_string(), "-c".to_string()];
        assert_eq!(
            inline_args_style("/usr/bin/env", &env_fish),
            InlineArgsStyle::FishCommandText
        );
        // mise hands `env` each word as an argument, so only an `-S` string is read for quotes,
        // `$` and `#`: a setting that contains them is a literal value.
        let env_bash = [
            "COLOR=#fff".to_string(),
            "bash".to_string(),
            "-c".to_string(),
        ];
        assert_eq!(
            inline_args_style("/usr/bin/env", &env_bash),
            InlineArgsStyle::PosixCommandText
        );
        let args = ["a file".to_string()];
        assert_eq!(
            append_inline_args("ls", &args, inline_args_style("env", &env_bash)).unwrap(),
            "ls 'a file'"
        );
        let env_split = ["-S".to_string(), "#fff bash".to_string(), "-c".to_string()];
        assert_eq!(
            inline_args_style("/usr/bin/env", &env_split),
            InlineArgsStyle::Unknown
        );
    }

    #[test]
    fn test_append_inline_args_uses_cmd_quoting() {
        let args = ["a with space".to_string(), "a&b".to_string()];
        assert_eq!(
            append_inline_args("echo", &args, InlineArgsStyle::CmdCommandText).unwrap(),
            r#"echo "a with space" "a&b""#
        );
        // An inner quote must not end cmd's quoting and expose the `&` after it.
        let args = [r#"x" & echo INJECTED"#.to_string(), "%PATH%".to_string()];
        assert_eq!(
            append_inline_args("echo said", &args, InlineArgsStyle::CmdCommandText).unwrap(),
            r#"echo said ^"x\^" ^& echo INJECTED^" ^%PATH^%"#
        );
    }

    #[test]
    fn test_append_inline_args_keeps_separate_argv_off_command_text() {
        let args = ["a with space".to_string()];
        assert_eq!(
            append_inline_args("Write-Output $args", &args, InlineArgsStyle::SeparateArgv).unwrap(),
            "Write-Output $args"
        );
    }

    #[test]
    #[cfg(windows)]
    fn cmd_will_not_take_a_unc_working_directory() {
        // Measured on 2026.8.6 against \\wsl.localhost\<distro>\...: `cmd /c cd` printed
        // C:\Windows and the task still reported success, so the spawn has to be refused.
        assert!(cmd_shell_cannot_use_dir(
            "cmd.exe",
            Path::new(r"\\server\share\proj")
        ));
        // The verbatim form std hands back from canonicalize names the same directory.
        assert!(cmd_shell_cannot_use_dir(
            "cmd.exe",
            Path::new(r"\\?\UNC\server\share\proj")
        ));
    }

    #[test]
    #[cfg(windows)]
    fn another_shell_on_the_same_unc_directory_is_left_alone() {
        // Control: pwsh runs in that directory correctly, so the shell is half of the decision.
        assert!(!cmd_shell_cannot_use_dir(
            "pwsh",
            Path::new(r"\\server\share\proj")
        ));
    }

    #[test]
    #[cfg(windows)]
    fn cmd_on_an_ordinary_directory_is_left_alone() {
        // Control: the UNC shape is the other half. cmd is fine everywhere else.
        assert!(!cmd_shell_cannot_use_dir("cmd.exe", Path::new(r"C:\proj")));
    }

    #[test]
    #[cfg(windows)]
    fn the_error_names_the_directory_and_a_way_out() {
        let msg = unc_working_dir_error(Path::new(r"\\server\share\proj"));
        assert!(msg.contains(r"\\server\share\proj"), "{msg}");
        assert!(msg.contains("pwsh -c"), "{msg}");
        assert!(msg.contains("windows_default_inline_shell_args"), "{msg}");
    }
}
