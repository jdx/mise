//! The temporary sudo rule `mise bootstrap remote --initial-user` writes for
//! one run (see [`crate::remote_first_run`]), and the cleanup of one that a
//! run could not remove, such as after a dropped connection.
//!
//! mise recognizes the file only by its whole content: the marker line, then
//! one `NOPASSWD:ALL` rule for a plain account name. A file at the same path
//! with anything else in it is reported and left alone.

use jdx_err::Result;

/// Where the grant lives. sudo skips files in `/etc/sudoers.d` whose names
/// hold a `.`, so the temporary file it is written to first is never read.
pub const PATH: &str = "/etc/sudoers.d/mise-first-run";

/// The first line of every grant mise writes.
pub const MARKER: &str =
    "# Written by mise bootstrap remote --initial-user for one run; mise removes it.";

/// Set (to `1`) for the bootstrap that a first run starts as the inventory
/// user: the grant is that run's own, and the remote side removes it after.
pub const IN_USE_ENV: &str = "MISE_BOOTSTRAP_FIRST_RUN_GRANT";

/// The grant's content for `user`.
pub fn content(user: &str) -> String {
    format!("{MARKER}\n{user} ALL=(ALL) NOPASSWD:ALL\n")
}

/// The account a grant names, when `content` is exactly what [`content`]
/// writes for a plain account name.
pub fn grantee(content: &str) -> Option<&str> {
    let rule = content.strip_prefix(MARKER)?.strip_prefix('\n')?;
    let user = rule.strip_suffix(" ALL=(ALL) NOPASSWD:ALL\n")?;
    is_account_name(user).then_some(user)
}

/// The account names `[bootstrap.users]` accepts, plus `.`, which sudoers
/// reads unquoted, as long as sudoers reads them as one account: not `ALL`,
/// which matches every user, nor any other name in an alias's form
/// (uppercase letters, digits and `_`), which a `User_Alias` could expand.
pub fn is_account_name(name: &str) -> bool {
    let is_alias = name.starts_with(|c: char| c.is_ascii_uppercase())
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    if is_alias {
        return false;
    }
    let name = name.strip_suffix('$').unwrap_or(name);
    let mut chars = name.chars();
    !name.is_empty()
        && name.len() <= 32
        && chars
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// What is at [`PATH`].
#[derive(Debug, PartialEq, Eq)]
pub enum Found {
    /// A grant mise wrote for this account, which no run is using
    Leftover(String),
    /// A file mise did not write, or one it can no longer recognize
    NotOurs,
    /// A file that could not be read (sudo needs a password, say)
    Unreadable(String),
}

/// Whether a run's grant is left at [`PATH`]. Reading it needs root; with
/// `prompt` false, sudo is used only when it needs no password.
pub fn find(prompt: bool) -> Option<Found> {
    if !cfg!(unix) || std::env::var(IN_USE_ENV).is_ok_and(|value| value == "1") {
        return None;
    }
    find_at(PATH, prompt)
}

fn find_at(path: &str, prompt: bool) -> Option<Found> {
    let content = match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() => return Some(Found::NotOurs),
        Ok(_) => match read(path, prompt) {
            Ok(content) => content,
            Err(error) => return Some(Found::Unreadable(format!("{error:#}"))),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        // /etc/sudoers.d is often closed to other users. A grant for this
        // account lets it sudo without a password, so when sudo would ask
        // for one, no grant names it; otherwise look as root
        Err(error) if !mise_ui::sudo::elevates_without_prompt() => {
            debug!("could not check for {path}: {error}");
            return None;
        }
        Err(_) => return interpret_inspection(path, inspect_as_root(path)),
    };
    Some(match grantee(&content) {
        Some(user) => Found::Leftover(user.to_string()),
        None => Found::NotOurs,
    })
}

fn interpret_inspection(path: &str, result: Result<Option<Option<String>>>) -> Option<Found> {
    let content = match result {
        Ok(Some(Some(content))) => content,
        Ok(Some(None)) => return Some(Found::NotOurs),
        Ok(None) => return None,
        Err(error) if error.is::<mise_ui::sudo::PasswordRequired>() => {
            debug!("could not check for {path}: {error}");
            return None;
        }
        Err(error) => return Some(Found::Unreadable(format!("{error:#}"))),
    };
    Some(match grantee(&content) {
        Some(user) => Found::Leftover(user.to_string()),
        None => Found::NotOurs,
    })
}

/// Exits 3 when nothing is at `$1`, 4 when something other than a regular
/// file is, and otherwise prints the file.
const INSPECT_SCRIPT: &str = r#"[ -e "$1" ] || [ -L "$1" ] || exit 3; { [ -f "$1" ] && [ ! -L "$1" ]; } || exit 4; cat -- "$1""#;

/// What is at `path`, looked at through sudo, which needs no password:
/// nothing, something other than a file (`Some(None)`), or a file's content.
fn inspect_as_root(path: &str) -> Result<Option<Option<String>>> {
    let args = ["-c", INSPECT_SCRIPT, "sh", path].map(String::from);
    let output = mise_ui::sudo::output_quietly("sh", &args, &[])?;
    match output.status.code() {
        Some(0) => Ok(Some(Some(String::from_utf8(output.stdout)?))),
        Some(3) => Ok(None),
        Some(4) => Ok(Some(None)),
        _ => jdx_err::bail!(
            "sudo could not look at {path}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

fn read(path: &str, prompt: bool) -> Result<String> {
    if let Ok(content) = std::fs::read_to_string(path) {
        return Ok(content);
    }
    if !prompt && !mise_ui::sudo::elevates_without_prompt() {
        jdx_err::bail!("reading it needs sudo, which would ask for a password");
    }
    let output = mise_ui::sudo::output("cat", &["--".to_string(), path.to_string()], &[])?;
    if !output.status.success() {
        jdx_err::bail!(
            "sudo cat {path} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// Removes the file `$1` when it holds exactly `$2`, the grant mise wrote,
/// and refuses (exit 3) to remove anything else; with `$3` set to `ours`,
/// anything else is left without an error, for a grant that may never have
/// been written. Run as root. It checks the content just before removing
/// the file, which narrows the window but does not close it: a root process
/// that replaces the file between the two could still lose its file.
pub(crate) const REMOVE_SCRIPT: &str = r#"f=$1
test -e "$f" || exit 0
current=$(cat -- "$f" && echo x) || exit 1
if test "$current" != "${2}x"; then
  test "${3:-}" = ours && exit 0
  echo "$f is not the grant mise wrote; leaving it" >&2
  exit 3
fi
rm -f -- "$f""#;

/// One line about what [`find`] found, for status output.
pub fn describe(found: &Found) -> String {
    match found {
        Found::Leftover(user) => format!(
            "{PATH} lets {user} sudo without a password: a `mise bootstrap remote --initial-user` run left it behind, and the next `mise bootstrap` removes it"
        ),
        Found::NotOurs => format!(
            "{PATH} exists but is not the grant `mise bootstrap remote --initial-user` writes; mise leaves it alone"
        ),
        Found::Unreadable(reason) => format!(
            "{PATH} exists and may be a grant a `mise bootstrap remote --initial-user` run left behind, but mise could not read it: {reason}"
        ),
    }
}

/// Remove a grant a first run left behind, at the end of `mise bootstrap`,
/// which may have needed its sudo. Anything else at [`PATH`] is reported
/// and kept.
pub fn clean_up(dry_run: bool) -> Result<()> {
    let Some(found) = find(!dry_run) else {
        return Ok(());
    };
    let Found::Leftover(user) = &found else {
        warn!("{}", describe(&found));
        return Ok(());
    };
    if dry_run {
        warn!(
            "{PATH} lets {user} sudo without a password, left behind by a `mise bootstrap remote --initial-user` run; would remove it"
        );
        return Ok(());
    }
    warn!(
        "removing {PATH}, which a `mise bootstrap remote --initial-user` run left behind and which lets {user} sudo without a password"
    );
    // checked again as it is removed: a file someone put there since is kept
    let args = ["-c", REMOVE_SCRIPT, "sh", PATH, &content(user)].map(String::from);
    let status = if mise_ui::sudo::is_root() {
        std::process::Command::new("sh").args(&args).status()?
    } else {
        mise_ui::sudo::output("sh", &args, &[])?.status
    };
    match status.code() {
        Some(0) => Ok(()),
        Some(3) => {
            warn!("{PATH} changed while mise was removing it; mise leaves it alone");
            Ok(())
        }
        _ => jdx_err::bail!("could not remove {PATH} ({status})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grantee_needs_the_exact_content() {
        assert_eq!(grantee(&content("ops")), Some("ops"));
        assert_eq!(grantee(&content("first.last")), Some("first.last"));
        // the rule alone, as someone might write it by hand
        assert_eq!(grantee("ops ALL=(ALL) NOPASSWD:ALL\n"), None);
        // anything more, anything less, or another rule
        assert_eq!(grantee(&format!("{}extra\n", content("ops"))), None);
        assert_eq!(grantee(content("ops").trim_end()), None);
        assert_eq!(
            grantee(&format!("{MARKER}\nops ALL=(ALL) ALL\n")),
            None,
            "a password rule is not mise's"
        );
        assert_eq!(
            grantee(&format!("{MARKER}\n%admin ALL=(ALL) NOPASSWD:ALL\n")),
            None
        );
        assert_eq!(
            grantee(&format!("{MARKER}\nops,root ALL=(ALL) NOPASSWD:ALL\n")),
            None
        );
        assert_eq!(grantee(&content("ALL")), None, "ALL is every user");
    }

    #[test]
    fn account_names_sudoers_reads_as_written() {
        for name in [
            "jdx",
            "_svc",
            "ci-runner",
            "first.last",
            "machine$",
            "Ops",
            "_ALL",
        ] {
            assert!(is_account_name(name), "{name}");
        }
        for name in [
            "", "1jdx", "ALL,root", "a:b", "a b", "%admin", "#0", "ALL", "ADMINS", "OPS_2",
        ] {
            assert!(!is_account_name(name), "{name}");
        }
        assert!(!is_account_name(&"a".repeat(33)));
    }

    #[test]
    fn interpret_inspection_ignores_password_refusal() {
        assert_eq!(
            interpret_inspection(PATH, Err(mise_ui::sudo::PasswordRequired.into())),
            None
        );
        assert_eq!(interpret_inspection(PATH, Ok(None)), None);
        assert_eq!(
            interpret_inspection(PATH, Ok(Some(None))),
            Some(Found::NotOurs)
        );
        assert_eq!(
            interpret_inspection(PATH, Ok(Some(Some(content("ops"))))),
            Some(Found::Leftover("ops".to_string()))
        );
        assert_eq!(
            interpret_inspection(PATH, Ok(Some(Some("ops ALL=(ALL) ALL\n".to_string())))),
            Some(Found::NotOurs)
        );
        assert!(matches!(
            interpret_inspection(PATH, Err(jdx_err::err!("boom"))),
            Some(Found::Unreadable(msg)) if msg.contains("boom")
        ));
    }
}
