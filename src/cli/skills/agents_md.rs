//! The line `mise skills sync --agents-md` adds to a project's `AGENTS.md`,
//! for agents that read that file and load no skills.

use std::io::Write;
use std::path::{Path, PathBuf};

use eyre::{Result, WrapErr, bail};

/// What an agent reads in `AGENTS.md`. `mise status` is the part that says it
/// is there already, whatever the rest of the line says.
pub(super) const POINTER: &str = "This project uses mise for its tools, environment variables and tasks. Run `mise status` before adding a version manager, an `.envrc`, or a Makefile target.";
const MARKER: &[u8] = b"mise status";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Added(PathBuf),
    Created(PathBuf),
    Present(PathBuf),
}

/// Adds [`POINTER`] to `AGENTS.md` in `root`, to `CLAUDE.md` when only that
/// exists, or to a new `AGENTS.md` when neither does. A file that already
/// names `mise status` is left as it is. A link is written through, so a
/// `CLAUDE.md` linked to `AGENTS.md` gets the line once.
pub(super) fn add_pointer(root: &Path) -> Result<Outcome> {
    let Some(path) = pick_file(root)? else {
        let path = root.join("AGENTS.md");
        crate::file::write(&path, format!("{POINTER}\n"))?;
        return Ok(Outcome::Created(path));
    };
    let content = std::fs::read(&path).wrap_err_with(|| format!("reading {}", path.display()))?;
    if content.windows(MARKER.len()).any(|w| w == MARKER) {
        return Ok(Outcome::Present(path));
    }
    // a blank line between the file's last line and the pointer
    let sep = match content.as_slice() {
        [] => "",
        [.., b'\n', b'\n'] => "",
        [.., b'\n'] => "\n",
        _ => "\n\n",
    };
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .wrap_err_with(|| format!("opening {}", path.display()))?;
    writeln!(file, "{sep}{POINTER}").wrap_err_with(|| format!("writing {}", path.display()))?;
    Ok(Outcome::Added(path))
}

/// `AGENTS.md`, else `CLAUDE.md`, of those that exist.
fn pick_file(root: &Path) -> Result<Option<PathBuf>> {
    for name in ["AGENTS.md", "CLAUDE.md"] {
        let path = root.join(name);
        if path.symlink_metadata().is_err() {
            continue;
        }
        // writing through a link that goes nowhere would create a file
        // wherever it points
        if !path.is_file() {
            bail!("{} is not a file", path.display());
        }
        return Ok(Some(path));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn creates_agents_md() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("AGENTS.md");
        assert_eq!(
            add_pointer(dir.path()).unwrap(),
            Outcome::Created(path.clone())
        );
        assert_eq!(read(&path), format!("{POINTER}\n"));
        assert_eq!(add_pointer(dir.path()).unwrap(), Outcome::Present(path));
    }

    #[test]
    fn appends_after_a_blank_line() {
        for (before, after) in [
            ("", format!("{POINTER}\n")),
            ("# Guide", format!("# Guide\n\n{POINTER}\n")),
            ("# Guide\n", format!("# Guide\n\n{POINTER}\n")),
            ("# Guide\n\n", format!("# Guide\n\n{POINTER}\n")),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("AGENTS.md");
            std::fs::write(&path, before).unwrap();
            assert_eq!(
                add_pointer(dir.path()).unwrap(),
                Outcome::Added(path.clone())
            );
            assert_eq!(read(&path), after, "{before:?}");
        }
    }

    #[test]
    fn claude_md_only_when_agents_md_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let claude = dir.path().join("CLAUDE.md");
        std::fs::write(&claude, "x\n").unwrap();
        assert_eq!(
            add_pointer(dir.path()).unwrap(),
            Outcome::Added(claude.clone())
        );
        assert!(!dir.path().join("AGENTS.md").exists());

        let agents = dir.path().join("AGENTS.md");
        std::fs::write(&agents, "y\n").unwrap();
        assert_eq!(add_pointer(dir.path()).unwrap(), Outcome::Added(agents));
        assert_eq!(read(&claude), format!("x\n\n{POINTER}\n"));
    }

    #[test]
    fn an_existing_mention_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("AGENTS.md");
        let mine = "Run `mise status` first.\n";
        std::fs::write(&path, mine).unwrap();
        assert_eq!(
            add_pointer(dir.path()).unwrap(),
            Outcome::Present(path.clone())
        );
        assert_eq!(read(&path), mine);
    }

    #[cfg(unix)]
    #[test]
    fn writes_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let agents = dir.path().join("AGENTS.md");
        let claude = dir.path().join("CLAUDE.md");
        std::fs::write(&claude, "x\n").unwrap();
        std::os::unix::fs::symlink("CLAUDE.md", &agents).unwrap();
        add_pointer(dir.path()).unwrap();
        assert!(agents.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(read(&claude), format!("x\n\n{POINTER}\n"));
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_link_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("nowhere.md", dir.path().join("AGENTS.md")).unwrap();
        assert!(add_pointer(dir.path()).is_err());
        assert!(!dir.path().join("nowhere.md").exists());
    }
}
