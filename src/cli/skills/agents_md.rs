//! The line `mise skills sync --agents-md` adds to a project's `AGENTS.md`,
//! for agents that read that file and load no skills.

use std::io::{Read, Write};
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
/// names `mise status` is left as it is. A link within the project is written
/// through, so a `CLAUDE.md` linked to `AGENTS.md` gets the line once; one
/// that leads out of the project is refused.
pub(super) fn add_pointer(root: &Path) -> Result<Outcome> {
    if let Some((path, target)) = pick_file(root)? {
        return append(root, path, &target);
    }
    let path = root.join("AGENTS.md");
    // only if it is still missing: a file that appeared since is appended to
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => {
            writeln!(file, "{POINTER}").wrap_err_with(|| format!("writing {}", path.display()))?;
            Ok(Outcome::Created(path))
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => match pick_file(root)? {
            Some((path, target)) => append(root, path, &target),
            None => bail!("{} appeared and went away while writing it", path.display()),
        },
        Err(err) => Err(err).wrap_err_with(|| format!("creating {}", path.display())),
    }
}

/// Appends [`POINTER`] to `target`, which `path` names, unless it is there.
/// A read-only file that has it is fine; the file written is read again
/// through the same handle.
fn append(root: &Path, path: PathBuf, target: &Path) -> Result<Outcome> {
    let has_marker = |content: &[u8]| content.windows(MARKER.len()).any(|w| w == MARKER);
    let content = std::fs::read(target).wrap_err_with(|| format!("reading {}", path.display()))?;
    if has_marker(&content) {
        return Ok(Outcome::Present(path));
    }
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .open(target)
        .wrap_err_with(|| format!("opening {}", path.display()))?;
    let mut content = vec![];
    file.read_to_end(&mut content)
        .wrap_err_with(|| format!("reading {}", path.display()))?;
    if has_marker(&content) {
        return Ok(Outcome::Present(path));
    }
    // the guide may have been replaced since it was checked: write only to
    // the file `path` still names, and only while that is in the project
    let open = same_file::Handle::from_file(file.try_clone()?)?;
    inside(root, &path)?;
    if same_file::Handle::from_path(&path)? != open {
        bail!(
            "{} changed while mise was adding the line; run it again",
            path.display()
        );
    }
    // a blank line between the file's last line and the pointer
    let sep = match content.as_slice() {
        [] => "",
        [.., b'\n', b'\n'] => "",
        [.., b'\n'] => "\n",
        _ => "\n\n",
    };
    writeln!(file, "{sep}{POINTER}").wrap_err_with(|| format!("writing {}", path.display()))?;
    Ok(Outcome::Added(path))
}

/// `AGENTS.md`, else `CLAUDE.md`, of those that exist, with the file it is
/// once links are followed.
fn pick_file(root: &Path) -> Result<Option<(PathBuf, PathBuf)>> {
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
        let target = inside(root, &path)?;
        return Ok(Some((path, target)));
    }
    Ok(None)
}

/// The file `path` leads to, if that is in the project. A link may lead to a
/// file the project does not own, such as a shared guide or a dotfile, which
/// only its owner should change.
fn inside(root: &Path, path: &Path) -> Result<PathBuf> {
    let target = path.canonicalize()?;
    if !target.starts_with(root.canonicalize()?) {
        bail!(
            "{} links to {}, outside the project; add the line there by hand:\n{POINTER}",
            path.display(),
            target.display()
        );
    }
    Ok(target)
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

    #[test]
    fn a_read_only_file_that_has_it_is_fine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("AGENTS.md");
        std::fs::write(&path, format!("{POINTER}\n")).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&path, perms).unwrap();
        assert_eq!(add_pointer(dir.path()).unwrap(), Outcome::Present(path));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_project_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        let shared = outside.path().join("shared.md");
        std::fs::write(&shared, "x\n").unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&shared, dir.path().join("AGENTS.md")).unwrap();
        let err = add_pointer(dir.path()).unwrap_err();
        assert!(format!("{err}").contains("outside the project"), "{err}");
        assert_eq!(read(&shared), "x\n");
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
