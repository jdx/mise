//! The shells mise runs inline commands and task files with, from settings.

use eyre::Result;
use mise_settings::Settings;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
use std::sync::OnceLock;

const UNIX_DEFAULT_FILE_SHELL_ARGS: &str = "sh";
const UNIX_DEFAULT_INLINE_SHELL_ARGS: &str = "sh -o errexit -c";
const WINDOWS_DEFAULT_FILE_SHELL_ARGS: &str = "cmd /c";
const WINDOWS_DEFAULT_INLINE_SHELL_ARGS: &str = "cmd /c";

/// The shell inline commands run under: `unix_default_inline_shell_args` or its Windows
/// counterpart, falling back to the built-in default when the setting is empty.
pub fn default_inline_shell(settings: &Settings) -> Result<Vec<String>> {
    let (sa, fallback) = if cfg!(windows) {
        (
            &settings.windows_default_inline_shell_args,
            WINDOWS_DEFAULT_INLINE_SHELL_ARGS,
        )
    } else {
        (
            &settings.unix_default_inline_shell_args,
            UNIX_DEFAULT_INLINE_SHELL_ARGS,
        )
    };
    let mut shell = split_default_shell_or_fallback(sa, fallback)?;
    maybe_no_profile(settings, &mut shell);
    Ok(shell)
}

/// The shell task files run under, chosen the same way as [`default_inline_shell`].
pub fn default_file_shell(settings: &Settings) -> Result<Vec<String>> {
    let (sa, fallback) = if cfg!(windows) {
        (
            &settings.windows_default_file_shell_args,
            WINDOWS_DEFAULT_FILE_SHELL_ARGS,
        )
    } else {
        (
            &settings.unix_default_file_shell_args,
            UNIX_DEFAULT_FILE_SHELL_ARGS,
        )
    };
    let mut shell = split_default_shell_or_fallback(sa, fallback)?;
    maybe_no_profile(settings, &mut shell);
    Ok(shell)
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
pub fn shell_from_extension(path: &Path) -> Option<Vec<String>> {
    match path.extension()?.to_str()?.to_lowercase().as_str() {
        "ps1" => Some(vec!["pwsh".to_string(), "-File".to_string()]),
        #[cfg(windows)]
        "vbs" => Some(vec!["cscript".to_string(), "//nologo".to_string()]),
        _ => None,
    }
}

/// The script `name` runs when no `PATH` lookup finds a program for it: the first `name.ps1` or
/// `name.vbs` in `paths`.
///
/// Windows' default `PATHEXT` leaves out `.PS1`, so a lookup of `foo` passes `foo.ps1` over. mise
/// counts that file as a command its tool provides and makes a `foo` shim for it.
#[cfg(windows)]
pub fn find_script(name: &Path, paths: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    // A path names its file directly, so there is nothing to look up.
    if name.components().count() != 1 {
        return None;
    }
    let names: Vec<String> = crate::file::executable_names(name.to_str()?)
        .into_iter()
        .filter(|name| shell_from_extension(Path::new(name)).is_some())
        .collect();
    paths.into_iter().find_map(|dir| {
        names
            .iter()
            .map(|name| dir.join(name))
            .find(|path| path.is_file())
    })
}

/// Inject `-NoProfile` into a PowerShell shell command when
/// `windows_powershell_no_profile` is enabled. No-op for other shells.
pub fn maybe_no_profile(settings: &Settings, shell: &mut Vec<String>) {
    if settings.windows_powershell_no_profile {
        crate::path::inject_powershell_no_profile(shell);
    }
}

fn split_default_shell_or_fallback(sa: &str, fallback: &str) -> Result<Vec<String>> {
    let shell = crate::path::split_shell_command(sa)?;
    if shell.is_empty() {
        crate::path::split_shell_command(fallback)
    } else {
        Ok(shell)
    }
}

static IMPLICIT_INLINE_SHELL: OnceLock<fn() -> bool> = OnceLock::new();

/// Register how to tell whether the inline shell is the implicit default rather
/// than one the user chose. Answering needs every config layer, so mise supplies it.
pub fn set_implicit_inline_shell(f: fn() -> bool) {
    let _ = IMPLICIT_INLINE_SHELL.set(f);
}

/// Whether the inline shell is the implicit default, so a command can be run directly
/// instead of through it. See [`set_implicit_inline_shell`].
pub fn implicit_inline_shell() -> bool {
    let f = IMPLICIT_INLINE_SHELL
        .get()
        .expect("mise_util::shells::set_implicit_inline_shell must be called first");
    f()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn find_script_finds_a_script_by_its_bare_name() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let script = second.path().join("Invoke-Thing.ps1");
        std::fs::write(&script, "").unwrap();
        std::fs::write(first.path().join("program.cmd"), "").unwrap();
        std::fs::write(first.path().join("plain"), "").unwrap();
        let find = |name: &str| {
            let paths = [first.path().to_path_buf(), second.path().to_path_buf()];
            find_script(Path::new(name), paths)
        };

        // The shim's name is lowercase, and so is the name it asks for.
        let found = find("invoke-thing").unwrap();
        assert!(crate::file::paths_eq(
            &found.canonicalize().unwrap(),
            &script.canonicalize().unwrap()
        ));
        // A program is the ordinary lookup's to find, and a file with no extension is no script.
        assert_eq!(find("program"), None);
        assert_eq!(find("plain"), None);
        assert_eq!(find("missing"), None);
        assert_eq!(find(&script.with_extension("").to_string_lossy()), None);
    }

    fn sv(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_split_default_shell_or_fallback_uses_fallback_for_empty_shell() {
        assert_eq!(
            split_default_shell_or_fallback("   ", "cmd /c").unwrap(),
            sv(&["cmd", "/c"])
        );
    }
    #[test]
    fn test_split_default_shell_or_fallback_preserves_custom_shell() {
        assert_eq!(
            split_default_shell_or_fallback("pwsh -Command", "cmd /c").unwrap(),
            sv(&["pwsh", "-Command"])
        );
    }
    #[test]
    fn test_split_default_shell_or_fallback_reports_parse_errors() {
        assert!(split_default_shell_or_fallback("\"unterminated", "cmd /c").is_err());
    }
}
