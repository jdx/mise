//! What a forced dotfiles apply replaces is moved aside, not deleted.
//!
//! The old file or directory goes to
//! `<state>/dotfiles-backups/<YYYYmmdd-HHMMSS>[-N]/<its full path>`, so it
//! says where it came from and no two share a place. The `dotfiles-backups`
//! directory is readable by its owner only.
//!
//! On the same filesystem it is renamed there, which keeps its content, mode,
//! owner, ACL and extended attributes. Across filesystems it is copied, and
//! the original is removed only once the whole copy is there.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::Mutex;

use jdx_err::{Result, WrapErr, bail};
use walkdir::WalkDir;

use mise_util::file::{self, display_path};

/// Where every backup is kept.
fn root() -> PathBuf {
    #[cfg(test)]
    {
        std::env::temp_dir().join(format!("mise-test-backups-{}", std::process::id()))
    }
    #[cfg(not(test))]
    {
        mise_util::dirs::STATE.join("dotfiles-backups")
    }
}

/// `path` as a relative path under a backup directory: `/home/me/.zshrc` is
/// `home/me/.zshrc`, and `C:\Users\me` is `C\Users\me`.
fn mirrored(path: &Path) -> Result<PathBuf> {
    let mut mirrored = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                    mirrored.push(char::from(drive).to_string());
                }
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                    mirrored.push("UNC");
                    mirrored.push(server);
                    mirrored.push(share);
                }
                Prefix::Verbatim(name) | Prefix::DeviceNS(name) => mirrored.push(name),
            },
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => bail!("{} holds `..`", display_path(path)),
            Component::Normal(name) => mirrored.push(name),
        }
    }
    if mirrored.as_os_str().is_empty() {
        bail!("{} is a whole filesystem", display_path(path));
    }
    Ok(mirrored)
}

/// Where a plan says the backup of `path` will go. `<time>` is chosen when it
/// is made.
pub(crate) fn planned(path: &Path) -> PathBuf {
    let mirrored = mirrored(path).unwrap_or_default();
    root().join("<time>").join(mirrored)
}

/// Move the real file or directory at `path` to a backup and return where it
/// went. A symlink or junction holds nothing but its destination, and a
/// missing path nothing at all: both are left alone and return `None`.
///
/// On an error the original is kept, and the caller must not go on to replace
/// it.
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
    let backup = move_into(&root(), path, metadata.is_dir())
        .wrap_err_with(|| format!("cannot back up {}, so it is kept", display_path(path)))?;
    info!(
        "files: moved {} to {}",
        display_path(path),
        display_path(&backup)
    );
    Ok(Some(backup))
}

/// The backup directory this process is filling, and what it holds.
static RUN: Mutex<Option<(PathBuf, Vec<PathBuf>)>> = Mutex::new(None);

/// Move `path` under `root`, never over or into an earlier backup.
fn move_into(root: &Path, path: &Path, is_dir: bool) -> Result<PathBuf> {
    if is_dir && resolved(root).starts_with(resolved(path)) {
        bail!("the backup directory {} is inside it", display_path(root));
    }
    let relative = mirrored(path)?;
    crate::history::store::create_private_dir(root)?;

    let mut run = RUN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let usable = run.as_ref().is_some_and(|(dir, kept)| {
        let backup = dir.join(&relative);
        dir.parent() == Some(root)
            && !kept.iter().any(|earlier| backup.starts_with(earlier))
            && backup.symlink_metadata().is_err()
    });
    if !usable {
        *run = Some((new_run(root)?, vec![]));
    }
    let Some((dir, kept)) = run.as_mut() else {
        bail!("no backup directory");
    };
    let backup = dir.join(&relative);
    if let Some(parent) = backup.parent() {
        file::create_dir_all(parent)?;
    }
    match std::fs::rename(path, &backup) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::CrossesDevices => copy_across(path, &backup)?,
        Err(err) => return Err(err.into()),
    }
    kept.push(backup.clone());
    Ok(backup)
}

/// `path` with the links in its existing part followed.
fn resolved(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|dir| {
            let rest = path.strip_prefix(dir).ok()?;
            Some(dunce::canonicalize(dir).ok()?.join(rest))
        })
        .unwrap_or_else(|| path.to_path_buf())
}

/// A directory under `root` that nothing else has used.
fn new_run(root: &Path) -> Result<PathBuf> {
    let time = jiff::ZonedDateTime::now()
        .strftime("%Y%m%d-%H%M%S")
        .to_string();
    let mut n = 1;
    loop {
        let name = match n {
            1 => time.clone(),
            n => format!("{time}-{n}"),
        };
        let dir = root.join(name);
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => n += 1,
            Err(err) => {
                return Err(err).wrap_err_with(|| format!("creating {}", display_path(&dir)));
            }
        }
    }
}

/// Move `from` to `to` on another filesystem.
///
/// `from` is first renamed beside itself, which proves it can be taken away at
/// all, so a copy is never made of something that would then be half removed.
/// If the copy fails it is put back and the partial copy discarded.
fn copy_across(from: &Path, to: &Path) -> Result<()> {
    let Some(name) = from.file_name() else {
        bail!("{} has no file name", display_path(from));
    };
    let mut aside = name.to_os_string();
    aside.push(format!(".mise-moving-{}", std::process::id()));
    let aside = from.with_file_name(aside);
    if aside.symlink_metadata().is_ok() {
        bail!("{} is in the way", display_path(&aside));
    }
    std::fs::rename(from, &aside)?;
    if let Err(err) = copy_tree(&aside, to) {
        discard(to);
        std::fs::rename(&aside, from).wrap_err_with(|| {
            format!("{} is now at {}", display_path(from), display_path(&aside))
        })?;
        return Err(err);
    }
    // the backup is complete, so what cannot be removed here loses nothing
    if let Err(err) = remove_tree(&aside) {
        warn!(
            "files: backed up {}, but could not remove {}: {err}",
            display_path(from),
            display_path(&aside)
        );
    }
    Ok(())
}

/// Copy the file or directory at `from` to the new path `to`, with the links
/// in it, its modes, owners, times and extended attributes.
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    let mut directories = vec![];
    for entry in WalkDir::new(from).follow_links(false) {
        let entry = entry?;
        let source = entry.path();
        let dest = match source.strip_prefix(from)? {
            rest if rest.as_os_str().is_empty() => to.to_path_buf(),
            rest => to.join(rest),
        };
        let kind = entry.file_type();
        if kind.is_dir() {
            std::fs::create_dir(&dest)?;
            directories.push((source.to_path_buf(), dest));
            continue;
        }
        if kind.is_symlink() {
            copy_link(source, &dest)?;
        } else if kind.is_file() {
            file::copy_tree_file(source, &dest)?;
        } else {
            bail!(
                "{} is neither a file, a directory nor a link",
                display_path(source)
            );
        }
        copy_metadata(source, &dest)
            .wrap_err_with(|| format!("copying the metadata of {}", display_path(source)))?;
    }
    // children first, so a read-only directory is filled before it is one
    for (source, dest) in directories.into_iter().rev() {
        copy_metadata(&source, &dest)
            .wrap_err_with(|| format!("copying the metadata of {}", display_path(&source)))?;
    }
    Ok(())
}

#[cfg(unix)]
fn copy_link(from: &Path, to: &Path) -> Result<()> {
    std::os::unix::fs::symlink(std::fs::read_link(from)?, to)?;
    Ok(())
}

#[cfg(windows)]
fn copy_link(from: &Path, to: &Path) -> Result<()> {
    use std::os::windows::fs::{FileTypeExt, symlink_dir, symlink_file};

    let dest = std::fs::read_link(from)?;
    if junction::get_target(from).is_ok() {
        // a volume mount point has no path a new junction could be given
        if !dest.is_absolute() {
            bail!("cannot copy the junction {}", display_path(from));
        }
        file::make_symlink(&dest, to)?;
    } else if !std::fs::symlink_metadata(from)?
        .file_type()
        .is_symlink_dir()
    {
        symlink_file(dest, to)?;
    } else if let Err(err) = symlink_dir(&dest, to) {
        // without the symlink privilege, a junction holds an absolute one
        if !dest.is_absolute() {
            return Err(err.into());
        }
        file::make_symlink(&dest, to)?;
    }
    Ok(())
}

#[cfg(unix)]
fn copy_metadata(from: &Path, to: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, lchown};

    use nix::fcntl::AT_FDCWD;
    use nix::sys::stat::{UtimensatFlags, utimensat};
    use nix::sys::time::TimeSpec;

    let source = std::fs::symlink_metadata(from)?;
    let link = source.file_type().is_symlink();
    // attributes can only be set on what its owner can write
    if !link {
        std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o700))?;
    }
    let dest = std::fs::symlink_metadata(to)?;
    if (source.uid(), source.gid()) != (dest.uid(), dest.gid()) {
        lchown(to, Some(source.uid()), Some(source.gid()))?;
    }
    match xattr::list(from) {
        Ok(names) => {
            for name in names {
                // the destination is labelled by its own policy
                if name == "security.selinux" {
                    continue;
                }
                let value = xattr::get(from, &name)?;
                if let Some(value) = value
                    && xattr::get(to, &name)?.as_ref() != Some(&value)
                {
                    xattr::set(to, &name, &value)?;
                }
            }
        }
        Err(err) if err.kind() == ErrorKind::Unsupported => {}
        Err(err) => return Err(err.into()),
    }
    // after the owner, whose change clears setuid and setgid
    if !link {
        std::fs::set_permissions(to, source.permissions())?;
    }
    utimensat(
        AT_FDCWD,
        to,
        &TimeSpec::new(source.atime() as _, source.atime_nsec() as _),
        &TimeSpec::new(source.mtime() as _, source.mtime_nsec() as _),
        UtimensatFlags::NoFollowSymlink,
    )?;
    Ok(())
}

/// Give `to` the attributes and times of `from`, neither following a link.
/// An explicit ACL is not kept: the copy takes the backup directory's.
#[cfg(windows)]
fn copy_metadata(from: &Path, to: &Path) -> Result<()> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL,
        FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_READONLY,
        FILE_ATTRIBUTE_SYSTEM, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_WRITE_ATTRIBUTES, FileBasicInfo,
        SetFileInformationByHandle,
    };

    let source = std::fs::symlink_metadata(from)?;
    let settable = FILE_ATTRIBUTE_READONLY
        | FILE_ATTRIBUTE_HIDDEN
        | FILE_ATTRIBUTE_SYSTEM
        | FILE_ATTRIBUTE_ARCHIVE
        | FILE_ATTRIBUTE_OFFLINE
        | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED;
    let info = FILE_BASIC_INFO {
        CreationTime: source.creation_time() as i64,
        LastAccessTime: source.last_access_time() as i64,
        LastWriteTime: source.last_write_time() as i64,
        ChangeTime: 0,
        // zero would leave them as they are
        FileAttributes: match source.file_attributes() & settable {
            0 => FILE_ATTRIBUTE_NORMAL,
            attributes => attributes,
        },
    };
    let dest = std::fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(to)?;
    // SAFETY: the handle is open and `info` is the structure this class takes.
    let set = unsafe {
        SetFileInformationByHandle(
            dest.as_raw_handle(),
            FileBasicInfo,
            std::ptr::from_ref(&info).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    if set == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

/// Remove a tree that has been copied, including its read-only directories.
fn remove_tree(path: &Path) -> std::io::Result<()> {
    if !std::fs::symlink_metadata(path)?.is_dir() {
        return std::fs::remove_file(path);
    }
    #[cfg(unix)]
    for entry in WalkDir::new(path).follow_links(false) {
        use std::os::unix::fs::PermissionsExt;
        let entry = entry?;
        if entry.file_type().is_dir() {
            let mut permissions = std::fs::symlink_metadata(entry.path())?.permissions();
            permissions.set_mode(permissions.mode() | 0o700);
            std::fs::set_permissions(entry.path(), permissions)?;
        }
    }
    std::fs::remove_dir_all(path)
}

/// Throw away the partial copy of a move that failed.
fn discard(path: &Path) {
    if path.symlink_metadata().is_ok()
        && let Err(err) = remove_tree(path)
    {
        warn!(
            "files: could not remove the partial backup {}: {err}",
            display_path(path)
        );
    }
}

/// Deletes the backups of a test at its end. The tests of a process share the folder, so only
/// one that makes backups can run at a time.
#[cfg(test)]
pub(crate) struct RemoveBackups {
    _only_one: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl RemoveBackups {
    pub(crate) fn at_the_end() -> Self {
        static ONE: Mutex<()> = Mutex::new(());
        let _only_one = ONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        Self { _only_one }
    }
}

#[cfg(test)]
impl Drop for RemoveBackups {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(root());
    }
}

/// The backups made of `path` by this test process, oldest first.
#[cfg(test)]
pub(crate) fn backups_of(path: &Path) -> Vec<PathBuf> {
    let Ok(relative) = mirrored(path) else {
        return vec![];
    };
    let mut found = std::fs::read_dir(root())
        .into_iter()
        .flatten()
        .flatten()
        .map(|run| run.path().join(&relative))
        .filter(|backup| backup.symlink_metadata().is_ok())
        .collect::<Vec<_>>();
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backup_path_says_where_it_came_from() -> Result<()> {
        if cfg!(windows) {
            assert_eq!(mirrored(Path::new(r"C:\a\b"))?, Path::new(r"C\a\b"));
            assert_eq!(
                mirrored(Path::new(r"\\host\share\a"))?,
                Path::new(r"UNC\host\share\a")
            );
        } else {
            assert_eq!(mirrored(Path::new("/a/b"))?, Path::new("a/b"));
            assert!(mirrored(Path::new("/")).is_err());
            assert!(mirrored(Path::new("/a/../b")).is_err());
        }
        Ok(())
    }

    #[test]
    fn what_is_moved_aside_is_never_overwritten() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("backups");
        let target = dir.path().join("settings");

        file::create_dir_all(&target)?;
        file::write(target.join("inner"), "first")?;
        let first = move_into(&root, &target, true)?;
        file::write(&target, "second")?;
        let second = move_into(&root, &target, false)?;
        assert_ne!(first, second);
        assert_eq!(file::read_to_string(first.join("inner"))?, "first");
        assert_eq!(file::read_to_string(&second)?, "second");

        // something under an earlier backup does not go into it
        file::create_dir_all(&target)?;
        file::write(target.join("other"), "third")?;
        let third = move_into(&root, &target.join("other"), false)?;
        assert!(!third.starts_with(&second) && !third.starts_with(&first));

        // a directory cannot be moved into itself
        assert!(move_into(&target.join("backups"), &target, true).is_err());
        assert!(target.is_dir());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn a_copy_keeps_junctions_and_directory_metadata() -> Result<()> {
        use std::os::windows::fs::MetadataExt;

        let dir = tempfile::tempdir()?;
        let from = dir.path().join("from");
        file::create_dir_all(from.join("sub"))?;
        file::write(from.join("sub/inner"), "inner")?;
        // walking this would never end
        junction::create(&from, from.join("sub/loop"))?;
        let attrib = std::process::Command::new("attrib")
            .args(["+h", "+r"])
            .arg(from.join("sub"))
            .status()?;
        assert!(attrib.success());
        let before = from.join("sub").metadata()?;

        let to = dir.path().join("to");
        copy_across(&from, &to)?;
        assert!(from.symlink_metadata().is_err());
        assert_eq!(file::read_to_string(to.join("sub/inner"))?, "inner");
        assert_eq!(junction::get_target(to.join("sub/loop"))?, from);
        let after = to.join("sub").metadata()?;
        assert_eq!(after.file_attributes(), before.file_attributes());
        assert_eq!(after.creation_time(), before.creation_time());
        assert_eq!(after.last_write_time(), before.last_write_time());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_move_across_filesystems_keeps_the_tree() -> Result<()> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

        let dir = tempfile::tempdir()?;
        let from = dir.path().join("from");
        file::create_dir_all(from.join("sub"))?;
        file::write(from.join("sub/secret"), "secret")?;
        symlink("nowhere", from.join("link"))?;
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        };
        mode(&from.join("sub/secret"), 0o400)?;
        mode(&from.join("sub"), 0o500)?;
        let written = from.join("sub/secret").metadata()?.mtime();

        let to = dir.path().join("to");
        copy_across(&from, &to)?;
        assert!(from.symlink_metadata().is_err());
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
        assert_eq!(file::read_to_string(to.join("sub/secret"))?, "secret");
        assert_eq!(std::fs::read_link(to.join("link"))?, Path::new("nowhere"));
        assert_eq!(to.join("sub/secret").metadata()?.mode() & 0o777, 0o400);
        assert_eq!(to.join("sub").metadata()?.mode() & 0o777, 0o500);
        assert_eq!(to.join("sub/secret").metadata()?.mtime(), written);
        mode(&to.join("sub"), 0o700)?;

        // a copy that cannot be finished puts the original back
        let socket = dir.path().join("broken");
        file::create_dir_all(&socket)?;
        file::write(socket.join("a"), "a")?;
        let _listener = std::os::unix::net::UnixListener::bind(socket.join("s"))?;
        let dest = dir.path().join("dest");
        assert!(copy_across(&socket, &dest).is_err());
        assert_eq!(file::read_to_string(socket.join("a"))?, "a");
        assert!(dest.symlink_metadata().is_err());
        Ok(())
    }
}
