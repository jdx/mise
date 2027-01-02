//! The executable the pull task runs as SYSTEM, and what to do when someone
//! other than an administrator could replace it. mise prints the PowerShell
//! commands that install a protected copy. It never runs them: they come from
//! the official installer, not from the executable that was refused, since
//! whoever can write that file chooses what a copy of it contains.

use std::path::{Path, PathBuf};

use jdx_err::{Report, Result, bail};

use super::destination::{self, Checks, Destination, choose};
use crate::shell::pwsh_escape_sq;
use crate::system::pull::{self, Paths};

const GUIDE: &str = "https://mise.jdx.dev/bootstrap/pull.html#windows-protected-mise";

/// Where a copy for the service can go in Program Files, best first. Another
/// is tried when one is taken by something else or does not qualify.
const DESTINATIONS: [&str; 2] = [r"mise\mise.exe", r"mise-pull\mise.exe"];

/// Administrators own the directory, they and SYSTEM can change it, and users
/// can read it and run what is in it. Program Files would also pass on full
/// control to whoever creates a file, which can be one account.
const DIRECTORY_ACL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)";

/// The rest of the commands need no protected `TEMP`.
const LEAVE_TMP: &str = r#"  $env:TEMP = $env:TMP = "$env:SystemRoot\Temp""#;
const REMOVE_TMP: &str =
    "Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue";

/// Only administrators and SYSTEM may be able to change the executable, its
/// directory, and every directory above it. `dir` is the pull directory,
/// unless it is the default one, and `next` is the command that continues
/// with another executable.
pub(super) fn check(
    bin: &Path,
    dir: Option<&Path>,
    next: impl FnOnce(&Path) -> String,
) -> Result<()> {
    let Err(refused) = pull::windows::check_executable(bin) else {
        return Ok(());
    };
    let candidates = match pull::windows::program_files() {
        Ok(dir) => DESTINATIONS.map(|path| dir.join(path)).to_vec(),
        Err(err) => {
            debug!("{err:#}");
            vec![]
        }
    };
    let checks = Checks {
        protected: &protected,
        protects_new: &pull::windows::check_install_dir,
        identify: &destination::version_with_pull_mode,
    };
    bail!(
        "{}",
        explain(bin, &refused, &candidates, &checks, dir, next)
    )
}

fn protected(path: &Path) -> Result<()> {
    if path.is_dir() {
        pull::check_root_only_path(path)
    } else {
        pull::windows::check_executable(path)
    }
}

/// The commands that repeat this `install` with `bin` as the executable, from
/// a new window.
pub(super) fn install_command(args: &[String], bin: &Path, paths: &Paths) -> String {
    let dir = std::env::var_os(pull::DIR_ENV).map(|_| paths.dir.as_path());
    let started_in = crate::env::original_cwd();
    let cwd = destination::moved_to();
    repeat_install(args, bin, dir, cwd.as_deref(), started_in.as_deref())
}

/// A new administrator window starts in the system directory, so go back to
/// `started_in`, which relative paths in the arguments refer to.
fn repeat_install(
    args: &[String],
    bin: &Path,
    dir: Option<&Path>,
    cwd: Option<&Path>,
    started_in: Option<&Path>,
) -> String {
    let words = destination::repeat_install(args, bin, dir, cwd);
    let words: Vec<_> = words[1..].iter().map(|word| argument(word)).collect();
    let run = format!("& {} {}", quote(bin), words.join(" "));
    match started_in {
        Some(dir) => format!("Set-Location -LiteralPath {}\n  {run}", quote(dir)),
        None => run,
    }
}

fn literal(text: &str) -> String {
    format!("'{}'", pwsh_escape_sq(text))
}

fn quote(path: &Path) -> String {
    literal(&path.to_string_lossy())
}

/// `word` as an argument of a program started by Windows PowerShell, which
/// puts quotes around one that has spaces and does not escape the quotes in
/// it.
fn argument(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_/:\\.=+".contains(c);
    // PowerShell splits `-a.b` and `-a:b` in two
    let option = word.starts_with('-') && word.contains(['.', ':']);
    if !word.is_empty() && word.chars().all(plain) && !option {
        return word.to_string();
    }
    if word.is_empty() {
        return r#"'""'"#.to_string();
    }
    let mut escaped = String::new();
    let mut backslashes = 0;
    for c in word.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                // those before a quote count double
                escaped.push_str(&"\\".repeat(backslashes + 1));
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
        escaped.push(c);
    }
    if word.contains(char::is_whitespace) {
        // these come before the closing quote that PowerShell adds
        escaped.push_str(&"\\".repeat(backslashes));
    }
    literal(&escaped)
}

fn explain(
    bin: &Path,
    refused: &Report,
    candidates: &[PathBuf],
    checks: &Checks,
    dir: Option<&Path>,
    next: impl FnOnce(&Path) -> String,
) -> String {
    let mut lines = vec![format!(
        "the pull task runs mise as SYSTEM, so only administrators may be able to change {}: {refused:#}",
        bin.display()
    )];
    let (destination, skipped) = choose(candidates, checks);
    lines.extend(skipped);

    let this = env!("CARGO_PKG_VERSION");
    // The elevated window still has the user's environment. PowerShell looks
    // for modules in the user's documents first, and the installer and
    // self-update work in TEMP, where the user's other programs can write.
    // CreateDirectory keeps the permissions of a directory that exists, so
    // the name is new each time.
    let prepare = |dest: &Path| {
        let dir = dest.parent().unwrap_or(dest);
        format!(
            r#"
In a new window, so that your PowerShell profile does not run as administrator: press Win+R, enter `powershell -NoProfile`, and press Ctrl+Shift+Enter. Then run:

  $env:PSModulePath = "$PSHOME\Modules"
  $dir = {}
  $acl = New-Object Security.AccessControl.DirectorySecurity
  $acl.SetSecurityDescriptorSddlForm('{DIRECTORY_ACL}')
  $tmp = "$dir\tmp-$([guid]::NewGuid())"
  [void][IO.Directory]::CreateDirectory($tmp, $acl)
  $env:TEMP = $env:TMP = $tmp"#,
            quote(dir)
        )
    };
    let dest = match destination {
        None => {
            lines.push(format!(
                "Install mise where only administrators can change it, and pass it with --mise-bin. See {GUIDE}"
            ));
            return lines.join("\n");
        }
        Some(Destination::Ready { bin: dest, version }) => {
            lines.push(format!(
                "\nmise {version} is already installed at {}, where only administrators can change it.",
                dest.display()
            ));
            if version.trim_end_matches("-DEBUG") != this {
                lines.push(format!(
                    "This is mise {this}. The commands below bring that copy to the same version."
                ));
                lines.push(prepare(&dest));
                // a failed one can leave files there that are still needed
                lines.push(format!(
                    "  & {} self-update --no-plugins {this}
  if ($LASTEXITCODE -eq 0) {{ {REMOVE_TMP} }}
{LEAVE_TMP}",
                    quote(&dest)
                ));
            }
            dest
        }
        Some(Destination::Install { bin: dest, .. }) => {
            lines.push(format!(
                "\nInstall a separate copy for the service. The official installer downloads mise {this} and checks its SHA-256, so nothing is copied from the file above."
            ));
            lines.push(prepare(&dest));
            let quoted = quote(&dest);
            lines.push(format!(
                r"  $env:MISE_VERSION = 'v{this}'
  $env:MISE_INSTALL_PATH = {quoted}
  $env:MISE_INSTALL_MODIFY_PATH = '0'
  $env:MISE_INSTALL_HELP = '0'
  irm https://mise.run/powershell | iex
  & {quoted} --version
{LEAVE_TMP}
  {REMOVE_TMP}"
            ));
            dest
        }
    };
    lines.push(format!(
        "\nThen continue with it, as administrator:\n\n  {}",
        next(&dest)
    ));
    let dir = dir.map_or_else(String::new, |dir| {
        format!(" --dir {}", argument(&dir.to_string_lossy()))
    });
    lines.push(format!(
        "\nYour own mise stays as it is, and updating it does not update the service's copy. Let the service update that with `& {} bootstrap pull install --self-update{dir}`.\nTo update it by hand, or to install it from a bootstrap config, see {GUIDE}",
        quote(&dest)
    ));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory with a space in its name, and a check that refuses what is
    /// named `writable` and what is in it. The real one needs administrator
    /// ownership up to the drive root; `e2e-win/bootstrap_pull.Tests.ps1`
    /// runs it.
    fn sandbox() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("with space");
        std::fs::create_dir(&base).unwrap();
        (tmp, base)
    }

    fn check_name(path: &Path) -> Result<()> {
        if path
            .components()
            .any(|part| part.as_os_str().to_string_lossy().starts_with("writable"))
        {
            bail!("refusing {}", path.display());
        }
        Ok(())
    }

    fn no_mise(_: &Path) -> Result<String> {
        bail!("it is not a mise with pull mode")
    }

    fn checks<'a>(identify: &'a dyn Fn(&Path) -> Result<String>) -> Checks<'a> {
        Checks {
            protected: &check_name,
            protects_new: &|path| {
                if path.ends_with("inherits") {
                    bail!("new files are not protected")
                }
                check_name(path)
            },
            identify,
        }
    }

    fn message(candidates: &[PathBuf], checks: &Checks) -> String {
        explain(
            Path::new(r"C:\Users\a b\mise.exe"),
            &jdx_err::err!(r"refusing C:\Users\a b"),
            candidates,
            checks,
            Some(Path::new(r"D:\pull dir")),
            |dest| format!("& {} continue", quote(dest)),
        )
    }

    fn has_line(message: &str, line: &str) {
        assert!(message.lines().any(|l| l == line), "{line}\n---\n{message}");
    }

    #[test]
    fn prints_commands_with_quoted_paths() {
        let (_tmp, base) = sandbox();
        let dest = base.join(r"it's\mise.exe");
        let message = message(std::slice::from_ref(&dest), &checks(&no_mise));
        assert!(
            message.contains(r"change C:\Users\a b\mise.exe: refusing C:\Users\a b"),
            "{message}"
        );
        let dir = quote(dest.parent().unwrap());
        assert!(dir.ends_with("it''s'"), "{dir}");
        for line in [
            format!("  $dir = {dir}"),
            format!("  $env:MISE_VERSION = 'v{}'", env!("CARGO_PKG_VERSION")),
            format!("  $env:MISE_INSTALL_PATH = {}", quote(&dest)),
            "  $env:MISE_INSTALL_MODIFY_PATH = '0'".to_string(),
            "  $env:TEMP = $env:TMP = $tmp".to_string(),
            format!("  & {} continue", quote(&dest)),
        ] {
            has_line(&message, &line);
        }
        // turning on self-update must not change another pin
        let update = format!(
            r"`& {} bootstrap pull install --self-update --dir 'D:\pull dir'`",
            quote(&dest)
        );
        assert!(message.contains(&update), "{message}");
        // nothing copies the executable that was refused
        assert!(!message.contains(r"'C:\Users\a b\mise.exe'"), "{message}");
        // and mise itself wrote nothing
        assert!(!dest.parent().unwrap().exists());
    }

    #[test]
    fn leaves_what_already_exists_alone() {
        let (_tmp, base) = sandbox();
        let unrelated = base.join("unrelated.exe");
        std::fs::write(&unrelated, "").unwrap();
        let writable_file = base.join("writable.exe");
        std::fs::write(&writable_file, "").unwrap();
        std::fs::create_dir(base.join("writable")).unwrap();
        let writable_parent = base.join(r"writable\mise\mise.exe");
        let directory = base.join("directory.exe");
        std::fs::create_dir(&directory).unwrap();
        // the access list of Program Files does for a new directory in it, but
        // not for an executable
        std::fs::create_dir(base.join("inherits")).unwrap();
        let inherits = base.join(r"inherits\mise.exe");
        let below = base.join(r"inherits\mise\mise.exe");
        let (destination, _) = choose(std::slice::from_ref(&below), &checks(&no_mise));
        assert!(matches!(destination, Some(Destination::Install { .. })));
        let free = base.join(r"free\mise.exe");
        let taken = [
            unrelated,
            writable_file,
            writable_parent,
            directory,
            inherits,
        ];

        let candidates: Vec<_> = taken.iter().cloned().chain([free.clone()]).collect();
        let (destination, skipped) = choose(&candidates, &checks(&no_mise));
        let missing = vec![base.join("free")];
        assert_eq!(
            destination,
            Some(Destination::Install { bin: free, missing })
        );
        assert_eq!(skipped.len(), taken.len(), "{skipped:#?}");
        for (path, reason) in taken.iter().zip(&skipped) {
            assert!(reason.contains(&path.display().to_string()), "{reason}");
        }
        assert!(skipped[0].contains("leave it alone: it is not a mise with pull mode"));

        let message = message(&taken, &checks(&no_mise));
        assert!(!message.contains("irm "), "{message}");
        assert!(message.contains("pass it with --mise-bin"), "{message}");
    }

    #[test]
    fn uses_a_mise_that_is_already_there() {
        let (_tmp, base) = sandbox();
        let dest = base.join("mise.exe");
        std::fs::write(&dest, "").unwrap();
        let candidates = [dest.clone()];

        let same = |_: &Path| Ok(format!("{}-DEBUG", env!("CARGO_PKG_VERSION")));
        let text = message(&candidates, &checks(&same));
        assert!(!text.contains("irm "), "{text}");
        assert!(!text.contains("$acl"), "{text}");
        has_line(&text, &format!("  & {} continue", quote(&dest)));

        let old = |_: &Path| Ok("2020.1.1".to_string());
        let text = message(&candidates, &checks(&old));
        assert!(!text.contains("irm "), "{text}");
        has_line(&text, "  $env:TEMP = $env:TMP = $tmp");
        let update = format!(
            "  & {} self-update --no-plugins {}",
            quote(&dest),
            env!("CARGO_PKG_VERSION")
        );
        has_line(&text, &update);
        // a failed update can need what is in there
        has_line(
            &text,
            &format!("  if ($LASTEXITCODE -eq 0) {{ {REMOVE_TMP} }}"),
        );
    }

    #[test]
    fn repeats_install_with_the_new_executable() {
        let args = [
            r"C:\Users\a b\mise.exe",
            "bootstrap",
            "pull",
            "install",
            "--mise-bin",
            r"C:\old.exe",
            "--allowed-signers",
            r".\signers",
            "--repo=https://example.com/a.git",
            "--env",
            "$x",
        ]
        .map(String::from);
        let repeated = repeat_install(
            &args,
            Path::new(r"C:\Program Files\mise\mise.exe"),
            Some(Path::new(r"C:\p q")),
            Some(Path::new(r"C:\moved")),
            Some(Path::new(r"C:\it's here")),
        );
        assert_eq!(
            repeated,
            r"Set-Location -LiteralPath 'C:\it''s here'
  & 'C:\Program Files\mise\mise.exe' --cd C:\moved bootstrap pull install --allowed-signers .\signers '--repo=https://example.com/a.git' --env '$x' --mise-bin 'C:\Program Files\mise\mise.exe' --dir 'C:\p q'"
        );
    }

    /// How Windows PowerShell passes them on, not PowerShell 7, which
    /// escapes quotes itself.
    #[test]
    fn arguments_reach_the_program_unchanged() {
        for (word, expected) in [
            ("--env", "--env"),
            (r".\signers", r".\signers"),
            (r"C:\a b\", r"'C:\a b\\'"),
            ("it's", "'it''s'"),
            ("$env:TEMP", "'$env:TEMP'"),
            ("-a.b", "'-a.b'"),
            (r#"say "hi""#, r#"'say \"hi\"'"#),
            (r#"back\"slash"#, r#"'back\\\"slash'"#),
            ("", r#"'""'"#),
        ] {
            assert_eq!(argument(word), expected, "{word}");
        }
    }
}
