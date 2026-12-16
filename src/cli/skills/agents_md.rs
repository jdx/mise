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

const NAMES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];

/// Adds [`POINTER`] to `AGENTS.md` in `root`, to `CLAUDE.md` when only that
/// exists, or to a new `AGENTS.md` when neither does. A file that already
/// names `mise status` is left as it is.
///
/// mise writes only to a regular file directly in `root`, with one name and
/// opened without following links, so what it changes is the project's own.
/// The one link it follows is from either guide to the other beside it, as
/// in `CLAUDE.md -> AGENTS.md`, which gets the line once.
pub(super) fn add_pointer(root: &Path) -> Result<Outcome> {
    if let Some((path, file)) = pick_file(root)? {
        return append(path, &file);
    }
    let path = root.join(NAMES[0]);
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
            Some((path, file)) => append(path, &file),
            None => bail!("{} appeared and went away while writing it", path.display()),
        },
        Err(err) => Err(err).wrap_err_with(|| format!("creating {}", path.display())),
    }
}

/// Appends [`POINTER`] to `file`, the regular file in the project root that
/// `path` names, unless it is there. Every read and the write go through
/// handles opened on `file` itself, so they reach the same file, in the
/// project, even if a link is put in its place meanwhile. A read-only file
/// that has the line is fine.
fn append(path: PathBuf, file: &Path) -> Result<Outcome> {
    let has_marker = |content: &[u8]| content.windows(MARKER.len()).any(|w| w == MARKER);
    let mut content = vec![];
    open_guide(&path, file, std::fs::OpenOptions::new().read(true))?
        .read_to_end(&mut content)
        .wrap_err_with(|| format!("reading {}", path.display()))?;
    if has_marker(&content) {
        return Ok(Outcome::Present(path));
    }
    let mut handle = open_guide(
        &path,
        file,
        std::fs::OpenOptions::new().read(true).append(true),
    )?;
    let mut content = vec![];
    handle
        .read_to_end(&mut content)
        .wrap_err_with(|| format!("reading {}", path.display()))?;
    if has_marker(&content) {
        return Ok(Outcome::Present(path));
    }
    // an editor that saved by replacing the file left this handle on the old
    // one, which agents no longer read
    if same_file::Handle::from_file(handle.try_clone()?)? != same_file::Handle::from_path(file)? {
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
    writeln!(handle, "{sep}{POINTER}").wrap_err_with(|| format!("writing {}", path.display()))?;
    Ok(Outcome::Added(path))
}

/// `AGENTS.md`, else `CLAUDE.md`, of those that exist, with the regular file
/// in `root` it is: itself, or the other guide it links to.
fn pick_file(root: &Path) -> Result<Option<(PathBuf, PathBuf)>> {
    for name in NAMES {
        let path = root.join(name);
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if meta.is_file() {
            return Ok(Some((path.clone(), path)));
        }
        if meta.is_symlink() {
            let link = std::fs::read_link(&path)?;
            let other = NAMES.into_iter().find(|other| {
                *other != name && link.components().eq(Path::new(other).components())
            });
            if let Some(other) = other {
                let file = root.join(other);
                if !file.symlink_metadata().is_ok_and(|m| m.is_file()) {
                    bail!(
                        "{} links to {}, which is not a regular file",
                        path.display(),
                        other
                    );
                }
                return Ok(Some((path, file)));
            }
            bail!(
                "{} links to {}; mise adds the line only to a guide in the project root, \
                 or through a link from one guide to the other beside it. Add it by hand:\n{POINTER}",
                path.display(),
                link.display()
            );
        }
        bail!("{} is not a file", path.display());
    }
    Ok(None)
}

/// Opens `file` as `opts` say if it is a regular file with one name, not a
/// link. A link put in its place, or a hard link that gives it a name
/// outside the project, is refused.
fn open_guide(path: &Path, file: &Path, opts: &mut std::fs::OpenOptions) -> Result<std::fs::File> {
    #[cfg(unix)]
    // a FIFO put in its place would block the open without O_NONBLOCK, which
    // changes nothing for a regular file
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        opts,
        nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK,
    );
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(
        opts,
        windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
    );
    let handle = opts
        .open(file)
        .wrap_err_with(|| format!("opening {} (a link is not followed)", path.display()))?;
    let meta = handle.metadata()?;
    if !meta.is_file() {
        bail!("{} is not a regular file", file.display());
    }
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(&meta) > 1 {
        bail!(
            "{} has other hard links, which may be outside the project. Add the line by hand:\n{POINTER}",
            file.display()
        );
    }
    Ok(handle)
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
        assert!(format!("{err}").contains("Add it by hand"), "{err}");
        assert_eq!(read(&shared), "x\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_another_file_in_the_project_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("docs")).unwrap();
        std::fs::write(dir.path().join("docs/guide.md"), "x\n").unwrap();
        std::os::unix::fs::symlink("docs/guide.md", dir.path().join("AGENTS.md")).unwrap();
        assert!(add_pointer(dir.path()).is_err());
        assert_eq!(read(&dir.path().join("docs/guide.md")), "x\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_is_refused_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("CLAUDE.md");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        std::os::unix::fs::symlink("CLAUDE.md", dir.path().join("AGENTS.md")).unwrap();
        assert!(add_pointer(dir.path()).is_err());
        std::fs::remove_file(dir.path().join("AGENTS.md")).unwrap();
        assert!(add_pointer(dir.path()).is_err());
        // past the type check, the open itself does not wait for a writer
        let opened = open_guide(&fifo, &fifo, std::fs::OpenOptions::new().read(true));
        assert!(opened.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_hard_link_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        let shared = outside.path().join("shared.md");
        std::fs::write(&shared, "x\n").unwrap();
        let dir = tempfile::tempdir().unwrap();
        if std::fs::hard_link(&shared, dir.path().join("AGENTS.md")).is_err() {
            return; // the two temp dirs are on different filesystems
        }
        let err = add_pointer(dir.path()).unwrap_err();
        assert!(format!("{err}").contains("hard links"), "{err}");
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
