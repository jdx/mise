//! What a forced dotfiles apply replaces is moved aside, not deleted.
//!
//! The old file or directory stays next to the target as `<target>.mise-bak`
//! (then `.mise-bak.1`, `.mise-bak.2`, ... so an earlier backup is never
//! overwritten). Moving it keeps its content, mode, owner, ACL and extended
//! attributes, and it stays in the same directory, so the backup is readable
//! by nobody who could not read the original.

use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use eyre::{Result, WrapErr, bail};

use mise_util::file::{self, display_path};

const SUFFIX: &str = ".mise-bak";
/// How many backups of one target can pile up before apply refuses to go on.
const MAX_BACKUPS: usize = 1000;

/// Whether `name` is the name [`move_aside`] gives a backup.
/// Compared as bytes: a name that is not UTF-8 is a backup name all the same.
pub(crate) fn is_backup_name(name: &OsStr) -> bool {
    let name = name.as_encoded_bytes();
    // the last suffix, after a stem that is not empty
    (1..name.len())
        .rev()
        .find_map(|at| name[at..].strip_prefix(SUFFIX.as_bytes()))
        .is_some_and(is_backup_tail)
}

/// Whether what follows the suffix is nothing, or `.<number>`.
fn is_backup_tail(rest: &[u8]) -> bool {
    rest.is_empty()
        || rest
            .strip_prefix(b".")
            .is_some_and(|n| !n.is_empty() && n.iter().all(u8::is_ascii_digit))
}

/// Whether `path` is a backup of `original`, or lies inside one.
pub(crate) fn is_backup_of(path: &Path, original: &Path) -> bool {
    let (Some(dir), Some(name)) = (original.parent(), original.file_name()) else {
        return false;
    };
    path.strip_prefix(dir)
        .ok()
        .and_then(|rest| rest.components().next())
        // compared as bytes, so two non-UTF-8 names are never taken for one
        .and_then(|first| {
            first
                .as_os_str()
                .as_encoded_bytes()
                .strip_prefix(name.as_encoded_bytes())
        })
        .and_then(|rest| rest.strip_prefix(SUFFIX.as_bytes()))
        .is_some_and(is_backup_tail)
}

/// Move the real file or directory at `path` to a backup name beside it and
/// return that name. A symlink or junction holds nothing but its destination,
/// and a missing path nothing at all: both are left alone and return `None`.
///
/// On an error the original is still where it was, and the caller must not
/// go on to replace it.
pub(crate) fn move_aside(path: &Path) -> Result<Option<PathBuf>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(err) => {
            return Err(err).wrap_err_with(|| format!("cannot inspect {}", display_path(path)));
        }
    };
    if file::is_symlink_or_junction(path) {
        return Ok(None);
    }
    let backup = move_to_free_name(path, metadata.is_dir())
        .wrap_err_with(|| format!("cannot back up {}, so it is kept", display_path(path)))?;
    info!(
        "files: moved {} to {}",
        display_path(path),
        display_path(&backup)
    );
    Ok(Some(backup))
}

/// Move `path` to the first free backup name, without ever replacing what
/// another run, or an earlier apply, left under one.
fn move_to_free_name(path: &Path, is_dir: bool) -> Result<PathBuf> {
    let Some(name) = path.file_name() else {
        bail!("{} has no file name", display_path(path));
    };
    for n in 0..MAX_BACKUPS {
        let mut backup_name = name.to_os_string();
        backup_name.push(SUFFIX);
        if n > 0 {
            backup_name.push(format!(".{n}"));
        }
        let backup = path.with_file_name(backup_name);
        if rename_into_free(path, &backup, is_dir)? {
            return Ok(backup);
        }
    }
    bail!(
        "{} backups of {} already exist; remove the ones you no longer need",
        MAX_BACKUPS,
        display_path(path)
    )
}

/// Rename `from` to `to` if nothing is there, and say whether it did.
fn rename_into_free(from: &Path, to: &Path, is_dir: bool) -> Result<bool> {
    match std::fs::symlink_metadata(to) {
        Ok(_) => return Ok(false),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    // a rename replaces a file, and an empty directory too, so claim the
    // name first: creating it fails if something got there since the check
    let claim = if is_dir {
        std::fs::create_dir(to)
    } else {
        std::fs::File::create_new(to).map(drop)
    };
    match claim {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::AlreadyExists => return Ok(false),
        Err(err) => return Err(err.into()),
    }
    let Err(err) = std::fs::rename(from, to) else {
        return Ok(true);
    };
    let removed = if is_dir {
        std::fs::remove_dir(to)
    } else {
        std::fs::remove_file(to)
    };
    if let Err(cleanup) = removed {
        return Err(err)
            .wrap_err_with(|| format!("an empty {} was left behind: {cleanup}", display_path(to)));
    }
    // not every Windows filesystem renames a directory over an empty one
    if cfg!(windows) && is_dir {
        // there a directory also renames over a file, so look again
        let taken = || std::fs::symlink_metadata(to).is_ok();
        if taken() {
            return Ok(false);
        }
        return match std::fs::rename(from, to) {
            Ok(()) => Ok(true),
            Err(_) if taken() => Ok(false),
            Err(err) => Err(err.into()),
        };
    }
    Err(err.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn earlier_backups_are_never_overwritten() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("zshrc");
        for content in ["first", "second", "third"] {
            std::fs::write(&target, content)?;
            move_aside(&target)?;
            assert!(!target.exists());
        }
        for (name, content) in [
            ("zshrc.mise-bak", "first"),
            ("zshrc.mise-bak.1", "second"),
            ("zshrc.mise-bak.2", "third"),
        ] {
            assert_eq!(std::fs::read_to_string(dir.path().join(name))?, content);
        }
        Ok(())
    }

    #[test]
    fn a_read_only_file_moves() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("conf");
        std::fs::write(&target, "mine")?;
        let mut permissions = std::fs::metadata(&target)?.permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&target, permissions)?;

        let backup = move_aside(&target)?.expect("moved");

        assert!(!target.exists());
        assert!(std::fs::metadata(&backup)?.permissions().readonly());
        Ok(())
    }

    #[test]
    fn a_directory_moves_whole_and_a_missing_path_is_nothing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("nvim");
        std::fs::create_dir(&target)?;
        std::fs::write(target.join("init.lua"), "mine")?;
        // an empty directory already holds the first name
        std::fs::create_dir(dir.path().join("nvim.mise-bak"))?;

        let backup = move_aside(&target)?.expect("moved");

        assert_eq!(backup, dir.path().join("nvim.mise-bak.1"));
        assert_eq!(std::fs::read_to_string(backup.join("init.lua"))?, "mine");
        assert_eq!(move_aside(&target)?, None);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn the_backup_keeps_the_mode_and_a_link_is_left_alone() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("netrc");
        std::fs::write(&target, "password")?;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600))?;

        let backup = move_aside(&target)?.expect("moved");

        assert_eq!(
            std::fs::metadata(&backup)?.permissions().mode() & 0o7777,
            0o600
        );
        std::os::unix::fs::symlink(&backup, &target)?;
        assert_eq!(move_aside(&target)?, None);
        assert!(target.is_symlink());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_backup_leaves_the_original() -> Result<()> {
        let dir = tempfile::tempdir()?;
        // too long once the suffix is added, whoever runs the test
        let target = dir.path().join("a".repeat(250));
        std::fs::write(&target, "mine")?;

        assert!(move_aside(&target).is_err());
        assert_eq!(std::fs::read_to_string(&target)?, "mine");
        Ok(())
    }

    #[test]
    fn a_backup_belongs_to_the_exact_name() {
        let original = Path::new("dir/conf");
        assert!(is_backup_of(Path::new("dir/conf.mise-bak"), original));
        assert!(is_backup_of(Path::new("dir/conf.mise-bak.2/x"), original));
        assert!(!is_backup_of(Path::new("dir/conf2.mise-bak"), original));
        assert!(!is_backup_of(Path::new("other/conf.mise-bak"), original));
        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            assert!(!is_backup_of(
                Path::new(OsStr::from_bytes(b"dir/a\xfe.mise-bak")),
                Path::new(OsStr::from_bytes(b"dir/a\xff")),
            ));
        }
    }

    #[test]
    fn backup_names() {
        assert!(is_backup_name(".zshrc.mise-bak".as_ref()));
        assert!(is_backup_name("server.key.mise-bak.12".as_ref()));
        assert!(!is_backup_name(".mise-bak".as_ref()));
        assert!(!is_backup_name("zshrc.mise-bak.old".as_ref()));
        assert!(!is_backup_name("zshrc.mise-bak.".as_ref()));
        assert!(!is_backup_name("zshrc.bak".as_ref()));
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let name = OsStr::from_bytes(b"conf\xff.mise-bak.1");
            assert!(is_backup_name(name));
            assert!(crate::history::tracked::is_apply_backup(
                Path::new("/h"),
                &Path::new("/h/dir").join(name)
            ));
            assert!(!is_backup_name(OsStr::from_bytes(b"conf.mise-bak.\xff")));
        }
    }
}
