use crate::path::{Path, PathBuf, PathExt};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt::Display;
use std::fs;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::symlink;
#[cfg(unix)]
use std::os::unix::prelude::*;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use bzip2::read::BzDecoder;
use flate2::read::GzDecoder;
use itertools::Itertools;
use jdx_err::bail;
use jdx_err::{Context, Result};
use jdx_tar::{Archive, EntryType, SkipReason, UnpackOptions};
use path_absolutize::Absolutize;
use sha2::{Digest, Sha256};
use std::sync::LazyLock as Lazy;
use walkdir::WalkDir;
use zip::ZipArchive;

use crate::progress::SingleReport;
use crate::{dirs, env};
use mise_settings::Settings;

pub fn open<P: AsRef<Path>>(path: P) -> Result<File> {
    let path = path.as_ref();
    trace!("open {}", display_path(path));
    File::open(path).wrap_err_with(|| format!("failed open: {}", display_path(path)))
}

pub fn read<P: AsRef<Path>>(path: P) -> Result<Vec<u8>> {
    let path = path.as_ref();
    trace!("cat {}", display_path(path));
    fs::read(path).wrap_err_with(|| format!("failed read: {}", display_path(path)))
}

pub fn size<P: AsRef<Path>>(path: P) -> Result<u64> {
    let path = path.as_ref();
    trace!("du -b {}", display_path(path));
    path.metadata()
        .map(|m| m.len())
        .wrap_err_with(|| format!("failed size: {}", display_path(path)))
}

pub fn append<P: AsRef<Path>, C: AsRef<[u8]>>(path: P, contents: C) -> Result<()> {
    let path = path.as_ref();
    trace!("append {}", display_path(path));
    fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .and_then(|mut f| f.write_all(contents.as_ref()))
        .wrap_err_with(|| format!("failed append: {}", display_path(path)))
}

/// Windows' `MAX_PATH`. Not a limit mise imposes — the point below is that some paths hit it long
/// before others do. It counts UTF-16 code units and includes the terminating NUL, so a path of
/// exactly `MAX_PATH` is already one too many.
///
/// Shared with mise's `cli::self_update`, which needs the same number for the opposite reason:
/// the file APIs can be escaped past this with a `\\?\` prefix, which is why `std::fs` copes with
/// long paths, but `CreateProcess` has no such escape hatch and simply will not start an
/// executable whose path reaches it.
#[cfg(windows)]
pub const MAX_PATH: usize = 260;

/// Why a Windows file operation on `path` probably failed, when the error says something a reader
/// cannot act on.
///
/// `None` on unix, always: deleting a running binary succeeds there, and `MAX_PATH` does not
/// exist. Splitting the remedy by platform rather than the wording follows
/// [`make_executable_hint`], where `chmod +x` was not merely unavailable on Windows but the wrong
/// instruction.
///
/// The error codes are the ones already spoken elsewhere in this file — see [`do_rename`] and
/// `should_retry_atomic_persist`, which retry on the same pair. This answers a different question
/// about them: not whether to try again, but what to tell the user when trying again will not help.
#[cfg(windows)]
fn windows_io_hint(path: &Path, err: &std::io::Error) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;

    // ERROR_ACCESS_DENIED (5) / ERROR_SHARING_VIOLATION (32). Unlike the transient locks that
    // `do_rename` retries through, a file held open by a running process stays held, so this is a
    // message rather than a retry.
    let in_use = err.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(err.raw_os_error(), Some(5) | Some(32));
    if in_use {
        return Some(
            "A file under it is in use. A program started from this directory — the tool itself, \
             an editor, or a shell sitting in it — is probably still running."
                .to_string(),
        );
    }
    // Only the errors Windows actually reports for an over-long path. Without this the branch
    // fires on anything that happens to occur deep in a tree -- a genuinely missing directory
    // would be answered with advice about path length.
    //
    // ERROR_PATH_NOT_FOUND (3) is what was measured; ERROR_INVALID_NAME (123) and
    // ERROR_FILENAME_EXCED_RANGE (206) are the other two Windows uses for the same cause. `3` is
    // ambiguous by nature -- a path can be both long and absent -- so the wording below suggests
    // rather than asserts.
    if !matches!(err.raw_os_error(), Some(3) | Some(123) | Some(206)) {
        return None;
    }
    // UTF-16 code units, which is what the limit counts. `OsStr::len()` is WTF-8 bytes on Windows,
    // so a path with any non-ASCII in it would measure long before Windows thought so.
    let units = path.as_os_str().encode_wide().count();
    if units < MAX_PATH - 16 {
        return None;
    }
    // Measured: `std::fs` itself copes well past `MAX_PATH` -- create_dir_all, write and rename all
    // succeeded at 490 units with long paths disabled -- so a "path not found" this close to the
    // limit is more likely the length than the missing directory it appears to be.
    Some(format!(
        "The path is {units} characters, at or near Windows' {MAX_PATH}-character limit, which \
         may be the real cause rather than a missing directory. mise writes through a temporary \
         file whose name is longer than the final one, so it crosses the limit first. Try a \
         shorter directory."
    ))
}

#[cfg(not(windows))]
fn windows_io_hint(_path: &Path, _err: &std::io::Error) -> Option<String> {
    None
}

/// Attach [`windows_io_hint`] to `err`, if it has anything to say about this path.
/// `msg`, plus whatever [`windows_io_hint`] can say about `err` at `path`.
///
/// `pub(crate)` because the operations that need it are not all in this module: `tempfile`'s
/// persist is used directly by the downloader too, and that is the call that fails first as a
/// path approaches `MAX_PATH`.
pub fn with_io_hint(msg: String, path: &Path, err: &std::io::Error) -> String {
    match windows_io_hint(path, err) {
        Some(hint) => format!("{msg}\n{hint}"),
        None => msg,
    }
}

pub fn remove_all<P: AsRef<Path>>(path: P) -> Result<()> {
    let path = path.as_ref();
    // `symlink_metadata`, not `metadata`: the latter resolves the entry before deciding what to do
    // with it, so a link that no longer points anywhere reports `NotFound` and falls through to
    // the no-op arm below — the entry stays on disk and the caller is told nothing. `mise link`
    // creates exactly such an entry whenever its target is moved or deleted. Resolving also made
    // the `is_symlink` test unreachable, since a followed link never reports as one.
    match fs::symlink_metadata(path).map(|m| m.file_type()) {
        // Removing the link, never what it points at. On Windows `make_symlink` writes a junction,
        // which is a directory carrying a reparse point: `remove_file` refuses it outright
        // (measured: `PermissionDenied`, live or dangling), so this goes through the helper that
        // deletes by handle after checking the reparse tag.
        Ok(x) if x.is_symlink() => {
            remove_symlink_or_junction(path)?;
        }
        Ok(x) if x.is_file() => {
            remove_file(path)?;
        }
        Ok(x) if x.is_dir() => {
            trace!("rm -rf {}", display_path(path));
            // `map_err` rather than `wrap_err_with`: the hint depends on the error, and
            // `wrap_err_with`'s closure is not given it.
            remove_dir_all_restoring_owner_access(path).map_err(|e| {
                let msg = with_io_hint(
                    // Not "rm -rf": mise calls `remove_dir_all`, and on Windows it is naming a
                    // command the reader does not have.
                    format!("failed to remove: {}", display_path(path)),
                    path,
                    &e,
                );
                jdx_err::err!(e).wrap_err(msg)
            })?;
        }
        _ => {}
    };
    Ok(())
}

/// [`fs::remove_dir_all`], retried once after the owner regains full access to every
/// directory in the tree. An archive can install directories without the owner's write bit (a
/// sealed `0555` runtime, or Go's read-only module cache), and nothing can be unlinked from such
/// a directory, so `mise uninstall` failed with "Permission denied" on what mise had installed.
fn remove_dir_all_restoring_owner_access(path: &Path) -> std::io::Result<()> {
    let result = fs::remove_dir_all(path);
    #[cfg(unix)]
    if let Err(err) = &result
        && err.kind() == std::io::ErrorKind::PermissionDenied
        && restore_owner_access(path).is_ok()
    {
        return fs::remove_dir_all(path);
    }
    result
}

#[cfg(unix)]
pub fn restore_owner_access(path: &Path) -> Result<()> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let Some(name) = path.file_name() else {
        bail!("no directory name in {}", display_path(path));
    };
    restore_owner_access_at(File::open(parent)?, name)
}

/// Give the owner read, write and search access to the directory `name` under `parent` and to
/// every directory below it. Each directory is opened relative to the descriptor of the one
/// holding it with `O_NOFOLLOW` and changed through its own descriptor, as [`remove_all_at`]
/// walks a tree, so neither a link in the tree nor one swapped in mid-walk can redirect the
/// change to a directory outside it. A directory the owner cannot open stops the walk.
#[cfg(unix)]
pub fn restore_owner_access_at<Fd: std::os::fd::AsFd>(
    parent: Fd,
    name: &std::ffi::OsStr,
) -> Result<()> {
    let fd = nix::fcntl::openat(
        &parent,
        name,
        nix::fcntl::OFlag::O_RDONLY
            | nix::fcntl::OFlag::O_DIRECTORY
            | nix::fcntl::OFlag::O_NOFOLLOW
            | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )?;
    let mode = nix::sys::stat::fstat(&fd)?.st_mode;
    if mode & 0o700 != 0o700 {
        nix::sys::stat::fchmod(&fd, nix::sys::stat::Mode::from_bits_truncate(mode | 0o700))?;
    }
    let mut directory = nix::dir::Dir::from_fd(fd)?;
    let entries = directory
        .iter()
        .map(|entry| entry.map(|entry| entry.file_name().to_owned()))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for entry in entries {
        let entry = std::ffi::OsStr::from_bytes(entry.to_bytes());
        if entry == "." || entry == ".." {
            continue;
        }
        let stat =
            nix::sys::stat::fstatat(&directory, entry, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW)?;
        let kind = nix::sys::stat::SFlag::from_bits_truncate(stat.st_mode & nix::libc::S_IFMT);
        if kind == nix::sys::stat::SFlag::S_IFDIR {
            restore_owner_access_at(&directory, entry)?;
        }
    }
    Ok(())
}

/// Remove `name` under `parent` and, for a directory, everything below it,
/// without following a symlink anywhere in the tree. Every entry is resolved
/// relative to a descriptor for the directory holding it: a symlink is
/// unlinked, never descended into, and a directory is opened with
/// `O_NOFOLLOW`, so an entry swapped for a symlink mid-walk fails the open
/// instead of redirecting the removal. Directories are removed bottom-up. A
/// missing `name` is not an error.
#[cfg(unix)]
pub fn remove_all_at<Fd: std::os::fd::AsFd>(parent: Fd, name: &std::ffi::OsStr) -> Result<()> {
    let stat =
        match nix::sys::stat::fstatat(&parent, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(nix::errno::Errno::ENOENT) => return Ok(()),
            Err(err) => return Err(err.into()),
        };
    // Compare the whole type field: sockets and block devices share the
    // directory bit.
    let kind = nix::sys::stat::SFlag::from_bits_truncate(stat.st_mode & nix::libc::S_IFMT);
    if kind == nix::sys::stat::SFlag::S_IFDIR {
        let fd = nix::fcntl::openat(
            &parent,
            name,
            nix::fcntl::OFlag::O_RDONLY
                | nix::fcntl::OFlag::O_DIRECTORY
                | nix::fcntl::OFlag::O_NOFOLLOW
                | nix::fcntl::OFlag::O_CLOEXEC,
            nix::sys::stat::Mode::empty(),
        )?;
        let mut directory = nix::dir::Dir::from_fd(fd)?;
        let entries = directory
            .iter()
            .map(|entry| entry.map(|entry| entry.file_name().to_owned()))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for entry in entries {
            if entry.as_bytes() != b"." && entry.as_bytes() != b".." {
                remove_all_at(&directory, std::ffi::OsStr::from_bytes(entry.to_bytes()))?;
            }
        }
        nix::unistd::unlinkat(parent, name, nix::unistd::UnlinkatFlags::RemoveDir)?;
    } else {
        nix::unistd::unlinkat(parent, name, nix::unistd::UnlinkatFlags::NoRemoveDir)?;
    }
    Ok(())
}

/// Removes a path, retrying when a concurrent writer recreates directory entries while
/// [`fs::remove_dir_all`] is running.
///
/// This remains a strict removal operation: if the directory is still non-empty after the
/// retries are exhausted, the final error is returned to the caller.
pub fn remove_all_with_retry<P: AsRef<Path>>(path: P) -> Result<()> {
    let path = path.as_ref();
    retry_remove_all(|| remove_all(path))
}

fn retry_remove_all(mut remove: impl FnMut() -> Result<()>) -> Result<()> {
    const MAX_RETRIES: u32 = 4;

    for retry in 0..MAX_RETRIES {
        match remove() {
            Ok(()) => return Ok(()),
            Err(err)
                if err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|err| err.kind() == std::io::ErrorKind::DirectoryNotEmpty) =>
            {
                std::thread::sleep(Duration::from_millis(10 * (1 << retry)));
            }
            Err(err) => return Err(err),
        }
    }
    remove()
}

/// Removes a path whose kind the caller does not know, resolving it first.
///
/// Resolving is why this is not what a cache or install walk wants: a link is
/// judged by what it points at. The remaining caller knows it is handling a
/// staged Homebrew payload, which has no links pointing out of it.
#[cfg(unix)]
pub fn remove_file_or_dir<P: AsRef<Path>>(path: P) -> Result<()> {
    let path = path.as_ref();
    match path.metadata().map(|m| m.file_type()) {
        Ok(x) if x.is_dir() => {
            remove_dir(path)?;
        }
        _ => {
            remove_file(path)?;
        }
    };
    Ok(())
}

pub fn remove_file<P: AsRef<Path>>(path: P) -> Result<()> {
    let path = path.as_ref();
    trace!("rm {}", display_path(path));
    fs::remove_file(path).wrap_err_with(|| format!("failed rm: {}", display_path(path)))
}

/// Like [`remove_file`], but a file that is not there is not an error.
///
/// Only the removal's own result is consulted, so a file another process writes
/// to the path just afterwards does not turn this into a failure. Windows
/// denies access to a file that another process is still removing, so that is
/// retried until the file is gone.
pub fn remove_file_if_exists<P: AsRef<Path>>(path: P) -> Result<()> {
    let path = path.as_ref();
    trace!("rm {}", display_path(path));
    match retry_transient_lock(|| fs::remove_file(path)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).wrap_err_with(|| format!("failed rm: {}", display_path(path)))
        }
        _ => Ok(()),
    }
}

pub async fn remove_file_async_if_exists<P: AsRef<Path>>(path: P) -> Result<()> {
    let path = path.as_ref();
    trace!("rm {}", display_path(path));
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).wrap_err_with(|| format!("failed rm: {}", display_path(path))),
    }
}

pub fn remove_dir<P: AsRef<Path>>(path: P) -> Result<()> {
    let path = path.as_ref();
    (|| -> Result<()> {
        if path.exists() && is_empty_dir(path)? {
            trace!("rmdir {}", display_path(path));
            fs::remove_dir(path)?;
        }
        Ok(())
    })()
    .wrap_err_with(|| format!("failed to remove_dir: {}", display_path(path)))
}

pub fn remove_dir_ignore<P: AsRef<Path>>(path: P, is_empty_ignore_files: Vec<&str>) -> Result<()> {
    let path = path.as_ref();
    (|| -> Result<()> {
        if path.exists() && is_empty_dir_ignore(path, is_empty_ignore_files)? {
            trace!("rm -rf {}", display_path(path));
            remove_all_with_warning(path)?;
        }
        Ok(())
    })()
    .wrap_err_with(|| format!("failed to remove_dir: {}", display_path(path)))
}

pub fn remove_all_with_warning<P: AsRef<Path>>(path: P) -> Result<()> {
    remove_all(&path).map_err(|e| {
        warn!("failed to remove {}: {}", path.as_ref().display(), e);
        e
    })
}

/// Whether a directory entry is there at all, without resolving it.
///
/// [`Path::exists`] answers about a link's *target*, so it is false for one whose target is gone —
/// and that entry is exactly the thing a caller asking "is there something here to remove, or to
/// tell the user about?" needs to find.
pub fn entry_exists<P: AsRef<Path>>(path: P) -> bool {
    fs::symlink_metadata(path.as_ref()).is_ok()
}

pub fn remove_all_with_progress<P: AsRef<Path>>(path: P, pr: &dyn SingleReport) -> Result<()> {
    let path = path.as_ref();
    // Not `exists()`: a link whose target is gone is still an entry to remove, and reporting
    // nothing to do would leave it behind exactly where a user went looking for it.
    if !entry_exists(path) {
        return Ok(());
    }
    pr.set_message(format!("remove {}", display_path(path)));
    remove_all_with_warning(path)
}

/// Renames `from` to `to`.
///
/// Warning: this is the raw `rename(2)`/`fs::rename` behavior. It is atomic on a
/// single filesystem, but it will fail if `from` and `to` are on different
/// mounts. If you need a cross-device-safe move, use [`move_file`] instead.
///
/// On Windows, retries transient failures (`ERROR_ACCESS_DENIED` / `ERROR_SHARING_VIOLATION`)
/// that commonly occur when antivirus or the OS still holds handles to files in the source
/// directory (e.g. after extracting an archive).
pub fn rename<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> Result<()> {
    let from = from.as_ref();
    let to = to.as_ref();
    try_rename(from, to).wrap_err_with(|| {
        format!(
            "failed rename: {} -> {}",
            display_path(from),
            display_path(to)
        )
    })
}

pub fn try_rename<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> std::io::Result<()> {
    let from = from.as_ref();
    let to = to.as_ref();
    trace!("mv {} {}", from.display(), to.display());
    do_rename(from, to)
}

#[cfg(windows)]
fn do_rename(from: &Path, to: &Path) -> std::io::Result<()> {
    // Renaming a freshly extracted directory fails while antivirus is still scanning the files
    // inside it, which takes tens of seconds for a multi-gigabyte archive such as flutter's.
    const MAX_ATTEMPTS: u32 = 20;
    const MAX_DELAY_MS: u64 = 5000;
    let mut last_err = None;
    for attempt in 0..MAX_ATTEMPTS {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if matches!(e.raw_os_error(), Some(5) | Some(32)) => {
                // ERROR_ACCESS_DENIED (5) or ERROR_SHARING_VIOLATION (32):
                // likely a transient lock from antivirus or the OS.
                // Exponential backoff from 50ms, capped at 5s (about a minute in total).
                last_err = Some(e);
                if attempt + 1 < MAX_ATTEMPTS {
                    let delay = (50u64 << attempt).min(MAX_DELAY_MS);
                    std::thread::sleep(std::time::Duration::from_millis(delay));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap())
}

#[cfg(not(windows))]
fn do_rename(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::rename(from, to)
}

/// Moves a path, falling back to copy+remove when source and destination are on different filesystems.
///
/// This preserves the normal `rename` behavior when possible, but avoids cross-device failures
/// (`ErrorKind::CrossesDevices`) when `from` and `to` live on separate mounts (for example, when
/// downloads are cached on one volume and installs are written to another). Directory fallbacks
/// preserve symlinks and file/directory permissions.
pub fn move_file<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> Result<()> {
    let from = from.as_ref();
    let to = to.as_ref();

    match try_rename(from, to) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::CrossesDevices => {
            if from.is_dir() {
                create_dir_all(to)?;
                copy_dir_all_preserve_symlinks(from, to)?;
                remove_all(from)?;
            } else {
                copy(from, to)?;
                remove_file(from)?;
            }
            Ok(())
        }
        Err(err) => Err(err).wrap_err_with(|| {
            format!(
                "failed move: {} -> {}",
                display_path(from),
                display_path(to)
            )
        }),
    }
}

pub fn copy<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> Result<()> {
    let from = from.as_ref();
    let to = to.as_ref();
    trace!("cp {} {}", from.display(), to.display());
    fs::copy(from, to)
        .wrap_err_with(|| {
            format!(
                "failed copy: {} -> {}",
                display_path(from),
                display_path(to)
            )
        })
        .map(|_| ())
}

/// Give `from`'s content a second name at `to` without duplicating it, falling back to a
/// copy.
///
/// A hard link needs both paths on one volume and a filesystem that supports them, so
/// failing is an ordinary outcome rather than an error worth surfacing.
pub fn hard_link_or_copy<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> Result<()> {
    let from = from.as_ref();
    let to = to.as_ref();
    match fs::hard_link(from, to) {
        Ok(()) => {
            trace!("ln {} {}", from.display(), to.display());
            Ok(())
        }
        Err(err) => {
            trace!(
                "ln {} {} failed ({err}), copying instead",
                from.display(),
                to.display()
            );
            copy(from, to)
        }
    }
}

pub fn copy_dir_all_preserve_symlinks(from: &Path, to: &Path) -> Result<()> {
    copy_dir_all_preserve_symlinks_skipping(from, to, &[], false, None, false)
}

/// Copies `from` into `to` like [`copy_dir_all_preserve_symlinks`], without
/// descending into top-level entries of `from` named in `skip_top_level`.
///
/// With `contained`, nothing is written through a link found in `to`: a file
/// replaces it, and a directory fails. Such a link may predate the copy, or be
/// one `from` holds under a name that differs only in case.
fn copy_dir_all_preserve_symlinks_skipping(
    from: &Path,
    to: &Path,
    skip_top_level: &[&str],
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))] preserve_directory_xattrs: bool,
    progress: Option<(&dyn SingleReport, &str)>,
    contained: bool,
) -> Result<()> {
    trace!("cp -a {} {}", from.display(), to.display());
    let permissions = fs::metadata(from)?.permissions();
    create_dir_all(to)?;
    let mut directory_permissions = vec![(to.to_path_buf(), permissions)];
    let entries = || {
        WalkDir::new(from)
            .follow_links(false)
            .min_depth(1)
            .into_iter()
            .filter_entry(|entry| {
                entry.depth() != 1
                    || !entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| skip_top_level.contains(&name))
            })
    };
    if let Some((pr, label)) = progress {
        let total = regular_file_bytes(entries());
        // The row counts the bytes copied so far, so the label carries the total.
        let size = bytesize::ByteSize::b(total).display().iec();
        pr.set_message(format!("copy {size} {label}"));
        // Position first: a reporter may refuse a total below the position the
        // previous step ended at.
        pr.set_position(0);
        pr.set_length(total);
    }
    for entry in entries() {
        let entry = entry?;
        let relative = entry.path().strip_prefix(from)?;
        let dest = to.join(relative);
        // Parents come before their children, so checking each entry as it
        // is reached covers every directory on the way to it.
        let dest_is_link = contained && dest.is_symlink();
        if entry.file_type().is_dir() {
            if dest_is_link {
                bail!(
                    "refusing to write through the link at {}",
                    display_path(&dest)
                );
            }
            create_dir_all(&dest)?;
            #[cfg(target_os = "macos")]
            if preserve_directory_xattrs {
                copy_directory_xattrs(entry.path(), &dest).wrap_err_with(|| {
                    format!(
                        "failed to copy extended attributes for {}",
                        display_path(entry.path())
                    )
                })?;
            }
            // walkdir's own `Permissions` type cannot be applied with `fs::set_permissions`.
            directory_permissions.push((dest, fs::symlink_metadata(entry.path())?.permissions()));
        } else if entry.file_type().is_symlink() {
            create_dir_all(dest.parent().unwrap())?;
            copy_link(entry.path(), &dest)?;
        } else if entry.file_type().is_file() {
            create_dir_all(dest.parent().unwrap())?;
            if dest_is_link {
                fs::remove_file(&dest)?;
            }
            copy_tree_file(entry.path(), &dest)?;
            if let Some((pr, _)) = progress {
                pr.inc(entry.metadata()?.len());
            }
        }
    }
    // Apply directory permissions after copying children so read-only source
    // directories do not prevent populating their destination.
    for (path, permissions) in directory_permissions.into_iter().rev() {
        fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

/// Copies one link of a tree copy. Where Windows does not permit symlinks, a junction is made.
fn copy_link(from: &Path, to: &Path) -> Result<()> {
    let link = SavedLink::read(from)?;
    if link.write(to).is_err() {
        make_symlink(&link.text, to)?;
    }
    Ok(())
}

/// A link that is to be made again as it was. [`restore_symlink`] knows only its text, and takes
/// the kind of a Windows link from what is there now, which is wrong for a link that leads nowhere.
#[derive(Debug)]
pub struct SavedLink {
    text: PathBuf,
    #[cfg(windows)]
    is_dir: bool,
    #[cfg(windows)]
    is_junction: bool,
}

impl SavedLink {
    pub fn read(link: &Path) -> Result<Self> {
        #[cfg(windows)]
        use std::os::windows::fs::FileTypeExt;

        Ok(Self {
            text: fs::read_link(link)?,
            #[cfg(windows)]
            is_dir: fs::symlink_metadata(link)?.file_type().is_symlink_dir(),
            #[cfg(windows)]
            is_junction: junction::get_target(link).is_ok(),
        })
    }

    /// The same kind of link with another text. A junction cannot be relative, so
    /// its kind is only kept for an absolute one.
    pub fn with_text(&self, text: PathBuf) -> Self {
        Self {
            #[cfg(windows)]
            is_dir: self.is_dir || self.is_junction,
            #[cfg(windows)]
            is_junction: self.is_junction && text.is_absolute(),
            text,
        }
    }

    /// Puts the link at `link`, replacing a link there.
    #[cfg(unix)]
    pub fn write(&self, link: &Path) -> Result<()> {
        make_symlink(&self.text, link)?;
        Ok(())
    }

    /// Puts the link at `link`, replacing a link there.
    #[cfg(windows)]
    pub fn write(&self, link: &Path) -> Result<()> {
        if is_symlink_or_junction(link) {
            remove_symlink_or_junction(link)?;
        }
        if self.is_junction {
            make_symlink(&self.text, link)?;
            return Ok(());
        }
        restore_symlink_as(&self.text, link, self.is_dir)
    }
}

/// Copies one file of a tree copy. On macOS `fs::copy` runs `fcopyfile(COPYFILE_ALL)`, which
/// copies the `UF_COMPRESSED` flag along with decompressed data. For a file stored with APFS/HFS+
/// compression, such as `Keka.app/Contents/MacOS/keka7zz`, that leaves a corrupt file that fails
/// every read with `Attribute not found` (and that `ditto` silently drops). Copy the data first,
/// then the metadata, so the flag is only set for data that is actually compressed.
#[cfg(target_os = "macos")]
pub fn copy_tree_file(from: &Path, to: &Path) -> Result<()> {
    use std::ffi::CString;

    let c_from = CString::new(from.as_os_str().as_bytes())?;
    let c_to = CString::new(to.as_os_str().as_bytes())?;
    // A clone shares the source's blocks and metadata, so it is cheap and keeps compression
    // intact. It only works for a new destination on the same APFS volume; otherwise fall back.
    // SAFETY: both paths are NUL-terminated and outlive the call, and a null state is allowed.
    let cloned = unsafe {
        nix::libc::copyfile(
            c_from.as_ptr(),
            c_to.as_ptr(),
            std::ptr::null_mut(),
            nix::libc::COPYFILE_ACL
                | nix::libc::COPYFILE_STAT
                | nix::libc::COPYFILE_XATTR
                | nix::libc::COPYFILE_DATA
                | nix::libc::COPYFILE_CLONE_FORCE,
        )
    } == 0;
    if cloned {
        return Ok(());
    }
    let steps = [
        nix::libc::COPYFILE_DATA,
        nix::libc::COPYFILE_ACL | nix::libc::COPYFILE_STAT | nix::libc::COPYFILE_XATTR,
    ];
    for flags in steps {
        // SAFETY: both paths are NUL-terminated and outlive the call, and a null state is allowed.
        let result = unsafe {
            nix::libc::copyfile(c_from.as_ptr(), c_to.as_ptr(), std::ptr::null_mut(), flags)
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error()).wrap_err_with(|| {
                format!(
                    "failed copy: {} -> {}",
                    display_path(from),
                    display_path(to)
                )
            });
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn copy_tree_file(from: &Path, to: &Path) -> Result<()> {
    copy(from, to)
}

/// The total size of the regular files in `entries`. Only sizes a progress bar, so
/// an entry that cannot be read counts as empty and is left for the copy to report.
fn regular_file_bytes(
    entries: impl Iterator<Item = Result<walkdir::DirEntry, walkdir::Error>>,
) -> u64 {
    entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| entry.metadata().ok())
        .map(|metadata| metadata.len())
        .sum()
}

pub fn write<P: AsRef<Path>, C: AsRef<[u8]>>(path: P, contents: C) -> Result<()> {
    let path = path.as_ref();
    trace!("write {}", display_path(path));
    fs::write(path, contents).wrap_err_with(|| format!("failed write: {}", display_path(path)))
}

pub struct PreparedAtomicWrite {
    temporary: tempfile::NamedTempFile,
    target: PathBuf,
    parent: PathBuf,
}

impl PreparedAtomicWrite {
    /// Atomically renames this already-written replacement into place.
    pub fn commit(self) -> Result<()> {
        // The hint matters most here. `tempfile`'s persist does not get the extended-length path
        // handling `std::fs` applies, so this is the operation that fails first as a path
        // approaches `MAX_PATH` -- measured breaking at a 253-character target while `fs::rename`
        // on the same tree succeeded at 415.
        persist_atomic(self.temporary, &self.target).map_err(|e| {
            let msg = format!("failed atomic write: {}", display_path(&self.target));
            // Resolve the hint before `wrap_err` takes `e` by value: `downcast_ref` borrows it,
            // and doing both in one expression leaves the borrow alive across the move.
            let msg = match e.downcast_ref::<std::io::Error>() {
                Some(io) => with_io_hint(msg, &self.target, io),
                None => msg,
            };
            e.wrap_err(msg)
        })?;
        sync_dir(&self.parent)?;
        Ok(())
    }
}

/// Writes and syncs a complete replacement beside `path` without changing `path` yet.
///
/// New files use ordinary write permissions subject to the process umask. Replacements preserve
/// the destination's existing Unix permissions.
pub fn prepare_atomic_write<P: AsRef<Path>, C: AsRef<[u8]>>(
    path: P,
    contents: C,
) -> Result<PreparedAtomicWrite> {
    let path = path.as_ref();
    trace!("prepare_atomic_write {}", display_path(path));
    let mut prepared = prepare_replacement(path, contents)?;
    prepared.temporary.as_file_mut().sync_all()?;
    Ok(prepared)
}

/// Writes a complete replacement beside `path`, then renames it into place without syncing
/// either. A crash of this process never leaves a partial file, but a power loss can lose the
/// write. For derived files written in bulk, which [`sync_files`] then makes durable together
/// on Linux: syncing each one as it is written costs a journal commit per file.
pub fn write_atomic_unsynced<P: AsRef<Path>, C: AsRef<[u8]>>(path: P, contents: C) -> Result<()> {
    let path = path.as_ref();
    trace!("write_atomic_unsynced {}", display_path(path));
    let prepared = prepare_replacement(path, contents)?;
    persist_atomic(prepared.temporary, &prepared.target)
        .wrap_err_with(|| format!("failed atomic write: {}", display_path(&prepared.target)))
}

/// How many files [`sync_files`] syncs at once. The threads only wait, and the more syncs are in
/// flight, the more of them share one journal commit and one device flush: 8000 files on an idle
/// ext4 NVMe disk took 4.4s on 16 threads, 2.3s on 64 and 0.8s on 256.
#[cfg(any(target_os = "linux", target_os = "android"))]
const SYNC_THREADS: usize = 256;

/// Makes a batch of files written with [`write_atomic_unsynced`] durable: each file, then the
/// directories that hold them.
///
/// **Writeback of every file is started before any of them is synced, and the syncs run
/// [`SYNC_THREADS`] at a time.** Syncing new files one after another costs a journal commit
/// apiece, since each sync allocates that file's blocks in a transaction of its own: about 10ms
/// a file on ext4. Started together, the allocations share a transaction, and concurrent syncs
/// share the commit and the device flush each one would otherwise wait for alone: about 0.1ms a
/// file.
///
/// It syncs only these files. `syncfs` is a single call, but it waits for every dirty page on
/// the filesystem, whoever wrote it, which is minutes beside a build.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn sync_files<P: AsRef<Path> + Sync>(paths: &[P]) -> Result<()> {
    sync_files_on(SYNC_THREADS, paths)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn sync_files_on<P: AsRef<Path> + Sync>(threads: usize, paths: &[P]) -> Result<()> {
    use std::sync::atomic::AtomicUsize;

    if paths.is_empty() {
        return Ok(());
    }
    trace!("sync {} files", paths.len());
    for path in paths {
        start_writeback(path.as_ref());
    }
    let next = AtomicUsize::new(0);
    let sync_remaining = || -> Result<()> {
        while let Some(path) = paths.get(next.fetch_add(1, Ordering::Relaxed)) {
            let path = path.as_ref();
            File::open(path)
                .and_then(|file| file.sync_all())
                .wrap_err_with(|| format!("failed to sync {}", display_path(path)))?;
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        // a thread that cannot start leaves its share to the others
        let workers: Vec<_> = (1..paths.len().min(threads))
            .filter_map(|_| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, sync_remaining)
                    .ok()
            })
            .collect();
        let mut result = sync_remaining();
        for worker in workers {
            let synced = worker
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            result = result.and(synced);
        }
        result
    })?;
    let dirs: BTreeSet<&Path> = paths
        .iter()
        .filter_map(|path| path.as_ref().parent())
        .collect();
    for dir in dirs {
        sync_dir(dir)?;
    }
    Ok(())
}

/// Asks the kernel to start writing `path`'s data without waiting for it. Only a hint, so a
/// failure is ignored: the sync that follows is what makes the file durable.
#[cfg(target_os = "linux")]
fn start_writeback(path: &Path) {
    let Ok(file) = File::open(path) else {
        return;
    };
    // SAFETY: the descriptor is open for the whole call, which takes no pointers.
    unsafe {
        nix::libc::sync_file_range(file.as_raw_fd(), 0, 0, nix::libc::SYNC_FILE_RANGE_WRITE);
    }
}

/// libc has no `sync_file_range` there; the syncs still share their commits.
#[cfg(target_os = "android")]
fn start_writeback(_path: &Path) {}

fn prepare_replacement<C: AsRef<[u8]>>(path: &Path, contents: C) -> Result<PreparedAtomicWrite> {
    let target = atomic_write_target(path)?;
    let path = target.as_path();
    let parent = path
        .parent()
        .ok_or_else(|| jdx_err::err!("path has no parent: {}", display_path(path)))?;
    let prefix = format!(
        ".{}.",
        path.file_name().unwrap_or_default().to_string_lossy()
    );
    let mut builder = tempfile::Builder::new();
    builder.prefix(&prefix);

    #[cfg(unix)]
    let existing_permissions = match fs::metadata(path) {
        Ok(metadata) => Some(metadata.permissions()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };

    #[cfg(unix)]
    if existing_permissions.is_none() {
        builder.permissions(fs::Permissions::from_mode(0o666));
    }

    let mut temporary = builder.tempfile_in(parent)?;

    #[cfg(unix)]
    if let Some(permissions) = existing_permissions {
        temporary.as_file().set_permissions(permissions)?;
    }

    temporary.write_all(contents.as_ref())?;

    let parent = parent.to_path_buf();
    Ok(PreparedAtomicWrite {
        temporary,
        target,
        parent,
    })
}

/// Writes a complete replacement beside `path`, then atomically renames it into place.
pub fn write_atomic<P: AsRef<Path>, C: AsRef<[u8]>>(path: P, contents: C) -> Result<()> {
    let path = path.as_ref();
    trace!("write_atomic {}", display_path(path));
    prepare_atomic_write(path, contents)?.commit()
}

pub fn atomic_write_target(path: &Path) -> Result<PathBuf> {
    const MAX_SYMLINKS: usize = 40;

    let mut target = path.to_path_buf();
    for followed in 0..=MAX_SYMLINKS {
        if !target.is_symlink() {
            return Ok(desymlink_path(&target));
        }
        if followed == MAX_SYMLINKS {
            break;
        }
        let link = fs::read_link(&target)
            .wrap_err_with(|| format!("failed to read symlink: {}", display_path(&target)))?;
        target = if link.is_absolute() {
            link
        } else {
            target.parent().unwrap_or_else(|| Path::new("")).join(link)
        };
    }

    bail!(
        "too many symlinks while resolving atomic write target: {}",
        display_path(path)
    )
}

pub fn persist_atomic(mut temporary: tempfile::NamedTempFile, path: &Path) -> Result<()> {
    const RETRIES: u32 = 20;

    for attempt in 0..=RETRIES {
        match temporary.persist(path) {
            Ok(_) => return Ok(()),
            Err(err) if should_retry_atomic_persist(&err.error) && attempt < RETRIES => {
                temporary = err.file;
                std::thread::sleep(Duration::from_millis(5 * u64::from(attempt + 1)));
            }
            Err(err) => return Err(err.error.into()),
        }
    }

    unreachable!("atomic persist retry loop should always return");
}

/// Runs `op`, retrying for about a second while Windows refuses the path as
/// locked (`ERROR_ACCESS_DENIED` / `ERROR_SHARING_VIOLATION`), as it does
/// while antivirus scans a file or another writer is replacing it. Elsewhere
/// `op` runs once.
pub fn retry_transient_lock<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    const RETRIES: u32 = 20;

    for attempt in 0..RETRIES {
        match op() {
            Err(err) if should_retry_atomic_persist(&err) => {
                std::thread::sleep(Duration::from_millis(5 * u64::from(attempt + 1)));
            }
            result => return result,
        }
    }
    op()
}

#[cfg(windows)]
fn should_retry_atomic_persist(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(err.raw_os_error(), Some(5) | Some(32))
}

#[cfg(not(windows))]
fn should_retry_atomic_persist(_err: &std::io::Error) -> bool {
    false
}

pub async fn write_async<P: AsRef<Path>, C: AsRef<[u8]>>(path: P, contents: C) -> Result<()> {
    let path = path.as_ref();
    trace!("write {}", display_path(path));
    tokio::fs::write(path, contents)
        .await
        .wrap_err_with(|| format!("failed write: {}", display_path(path)))
}

pub fn read_to_string<P: AsRef<Path>>(path: P) -> Result<String> {
    let path = path.as_ref();
    trace!("cat {}", path.display_user());
    fs::read_to_string(path)
        .wrap_err_with(|| format!("failed read_to_string: {}", path.display_user()))
}

/// Largest config file mise reads: `mise.toml`, `.tool-versions`, idiomatic
/// version files, `mise.lock`, `.miserc.toml` and task TOML. These are found in
/// whatever directory mise runs in, before anything is trusted, and are read
/// whole, so without a limit a checkout could make every prompt allocate as much
/// as the file holds. Real files are kilobytes: mise's own lockfile, covering
/// dozens of tools on every platform, is about 70 KiB, and a config file a
/// person writes is a few KiB. 16 MiB leaves more than two hundred times that
/// while keeping the cost of a hostile file small.
pub const CONFIG_FILE_LIMIT: u64 = 16 * 1024 * 1024;

fn config_file_too_large(path: &Path) -> jdx_err::Report {
    jdx_err::err!(
        "not reading {}: it is larger than {} MiB, the most mise reads from a config file",
        path.display_user(),
        CONFIG_FILE_LIMIT / 1024 / 1024
    )
}

/// Opens `path` only if it is a regular file, judged from the opened handle so
/// that nothing swapped in after an earlier check is read instead. On unix the
/// open does not block, so a pipe put in the file's place cannot hang it.
pub fn open_regular_file<P: AsRef<Path>>(path: P) -> std::io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, nix::libc::O_NONBLOCK);
    let file = options.open(path.as_ref())?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    Ok(file)
}

/// [`read_to_string`] for a config file, refusing one that is not a regular
/// file or is larger than [`CONFIG_FILE_LIMIT`].
pub fn read_config_to_string<P: AsRef<Path>>(path: P) -> Result<String> {
    let path = path.as_ref();
    trace!("cat {}", path.display_user());
    let file = open_regular_file(path).wrap_err_with(|| read_failed(path))?;
    read_config_body(path, file)
}

/// [`read_config_to_string`] for a file that may not exist: `None` when it
/// does not. mise looks for several such files on every run, and builds no
/// error for the missing ones: with `RUST_BACKTRACE` set, every error resolves
/// a backtrace from the binary's symbols, which costs milliseconds.
pub fn read_config_to_string_if_exists<P: AsRef<Path>>(path: P) -> Result<Option<String>> {
    let path = path.as_ref();
    trace!("cat {}", path.display_user());
    match open_regular_file(path) {
        Ok(file) => read_config_body(path, file).map(Some),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).wrap_err_with(|| read_failed(path)),
    }
}

fn read_failed(path: &Path) -> String {
    format!("failed read_to_string: {}", path.display_user())
}

fn read_config_body(path: &Path, file: File) -> Result<String> {
    read_config_from(path, file)
}

/// The text of the config file at `path` that `reader` yields, refused when it is
/// longer than [`CONFIG_FILE_LIMIT`]. The limit is judged on the bytes before they
/// are decoded, so a cutoff that splits a character reports the size, not invalid
/// UTF-8.
pub fn read_config_from<R: Read>(path: &Path, reader: R) -> Result<String> {
    let mut body = Vec::new();
    reader
        .take(CONFIG_FILE_LIMIT + 1)
        .read_to_end(&mut body)
        .wrap_err_with(|| read_failed(path))?;
    if body.len() as u64 > CONFIG_FILE_LIMIT {
        return Err(config_file_too_large(path));
    }
    String::from_utf8(body)
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "stream did not contain valid UTF-8",
            )
        })
        .wrap_err_with(|| read_failed(path))
}

/// Fails when `path` is a config file larger than [`CONFIG_FILE_LIMIT`], for
/// readers that open the file themselves. A file that cannot be inspected is
/// left to the reader to report.
pub fn ensure_config_file_size<P: AsRef<Path>>(path: P) -> Result<()> {
    let path = path.as_ref();
    match fs::metadata(path) {
        Ok(metadata) if metadata.len() > CONFIG_FILE_LIMIT => Err(config_file_too_large(path)),
        _ => Ok(()),
    }
}

/// [`read_config_to_string`] on the blocking pool, for async callers: the same
/// regular-file check and size limit, judged on the opened handle.
pub async fn read_config_to_string_async<P: AsRef<Path>>(path: P) -> Result<String> {
    let path = path.as_ref().to_path_buf();
    tokio::task::spawn_blocking(move || read_config_to_string(&path))
        .await
        .wrap_err("config file read was cancelled")?
}

/// The bytes of a UTF-8 byte-order mark, as [`decode_text`] matches them below.
pub const UTF8_BOM_BYTES: [u8; 3] = [0xef, 0xbb, 0xbf];

/// `s` without a leading UTF-8 byte-order mark.
///
/// Needed wherever mise matches on the *start* of a line it read from disk. `str::trim` does not
/// help: U+FEFF does not carry the Unicode `White_Space` property, so a mark left in front of a
/// `#!` or a `#MISE` defeats every prefix test silently. The writers that leave one there are
/// ordinary on Windows -- see [`decode_text`], which names them.
pub fn strip_utf8_bom(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

/// Decode text that may begin with a byte-order mark.
///
/// `std`'s UTF-8-only readers reject UTF-16 outright, which is how a checksum file sank an install
/// in #5399: PowerShell shipped `hashes.sha256` as UTF-16LE and mise stopped at "stream did not
/// contain valid UTF-8". Windows PowerShell 5.1's `Out-File` writes UTF-16LE by default, so any
/// project generating checksums that way produces the same thing.
///
/// Only a BOM switches the encoding. Detecting UTF-16 without one means guessing from the density
/// of NUL bytes, which can misfire on binary input; `Out-File` always writes a BOM, so the guess
/// buys nothing here. Input with no BOM is decoded as UTF-8, exactly as before.
pub fn decode_text(bytes: &[u8]) -> Result<String> {
    fn from_utf16(bytes: &[u8], to_u16: fn([u8; 2]) -> u16, label: &str) -> Result<String> {
        if !bytes.len().is_multiple_of(2) {
            bail!(
                "truncated {label} text: {} bytes is not a whole number of code units",
                bytes.len()
            );
        }
        let units = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| to_u16(*c))
            .collect_vec();
        String::from_utf16(&units).wrap_err_with(|| format!("invalid {label} text"))
    }

    match bytes {
        [0xef, 0xbb, 0xbf, rest @ ..] => {
            String::from_utf8(rest.to_vec()).wrap_err("invalid UTF-8 text after a UTF-8 BOM")
        }
        [0xff, 0xfe, rest @ ..] => from_utf16(rest, u16::from_le_bytes, "UTF-16LE"),
        [0xfe, 0xff, rest @ ..] => from_utf16(rest, u16::from_be_bytes, "UTF-16BE"),
        _ => String::from_utf8(bytes.to_vec())
            .wrap_err("invalid UTF-8 text, and no byte-order mark identifying another encoding"),
    }
}

/// The UTF-16 encoding `path` announces with a byte-order mark, if it announces one.
///
/// The marks are the ones [`decode_text`] matches, kept here rather than spelled out again at the
/// call site so there is one description of what a mark looks like.
///
/// A UTF-8 mark is deliberately not reported. `has_shebang` already looks past that one, so a
/// file carrying it is executable and never reaches a caller that needs to explain why it is not.
/// (Named without a link: that function is `#[cfg(windows)]` and this doc is built on unix too.)
///
/// Compiled for tests on every platform so the byte matching is checked everywhere, but only used
/// on Windows: on unix the execute bit decides what is executable, and a UTF-16 script with that
/// bit set fails at exec rather than being skipped.
#[cfg(any(windows, test))]
pub fn utf16_bom(path: &Path) -> Option<&'static str> {
    // `read_to_end` on a `take`, not `read_exact`: a one-byte file is a legitimate answer of
    // "no mark", and `read_exact` would fail on it. Same shape as `has_shebang` below.
    let bytes = std::fs::File::open(path)
        .and_then(|f| {
            use std::io::Read;
            let mut buf = Vec::with_capacity(2);
            f.take(2).read_to_end(&mut buf)?;
            Ok(buf)
        })
        .ok()?;
    match bytes[..] {
        [0xff, 0xfe] => Some("UTF-16LE"),
        [0xfe, 0xff] => Some("UTF-16BE"),
        _ => None,
    }
}

/// [`read_to_string`], but tolerant of a byte-order mark. See [`decode_text`].
///
/// Only reads *from disk* need this. Bodies fetched over HTTP already arrive decoded: reqwest's
/// `text()` goes through `text_with_charset` -> `encoding_rs::Encoding::decode`, which sniffs a BOM
/// and lets it override the declared charset. `std::fs::read_to_string` has no such step, and that
/// asymmetry is the only reason this function exists — reaching for it on an `HTTP.get_text` result
/// would be redundant.
pub fn read_to_string_bom<P: AsRef<Path>>(path: P) -> Result<String> {
    let path = path.as_ref();
    trace!("cat {}", path.display_user());
    let bytes = fs::read(path).wrap_err_with(|| format!("failed read: {}", path.display_user()))?;
    decode_text(&bytes).wrap_err_with(|| format!("failed to decode {}", path.display_user()))
}

pub async fn read_to_string_async<P: AsRef<Path>>(path: P) -> Result<String> {
    let path = path.as_ref();
    trace!("cat {}", path.display_user());
    tokio::fs::read_to_string(path)
        .await
        .wrap_err_with(|| format!("failed read_to_string: {}", path.display_user()))
}

pub fn create(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        create_dir_all(parent)?;
    }
    trace!("touch {}", display_path(path));
    File::create(path).wrap_err_with(|| format!("failed create: {}", display_path(path)))
}

pub fn create_dir_all<P: AsRef<Path>>(path: P) -> Result<()> {
    static LOCK: Lazy<Mutex<u8>> = Lazy::new(Default::default);
    let _lock = LOCK.lock().unwrap();

    let path = path.as_ref();
    if !path.exists() {
        trace!("mkdir -p {}", display_path(path));
        if let Err(err) = fs::create_dir_all(path) {
            // if not exists error
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(err)
                    .wrap_err_with(|| format!("failed create_dir_all: {}", display_path(path)));
            }
        }
    }
    Ok(())
}

/// A path formatted for a person to read: `$HOME` becomes `~`, a Windows extended-length prefix
/// is dropped, and separators settle on the host's.
///
/// The separator step lives here rather than in [`PathExt::display_user`] because that one also
/// feeds strings mise *matches* rather than shows — see [`crate::path::settle_display_separators`].
pub fn display_path<P: AsRef<Path>>(path: P) -> String {
    crate::path::settle_display_separators(path.as_ref().display_user())
}

pub fn display_filename<P: AsRef<Path>>(path: P) -> String {
    let path = path.as_ref();
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

pub fn display_rel_path<P: AsRef<Path>>(path: P) -> String {
    let path = path.as_ref();
    match path.strip_prefix(dirs::CWD.as_ref().unwrap()) {
        // Both halves take the host's separator. Hardcoding `./` and printing the remainder raw
        // produced `./mise-tasks\build` on Windows. Byte-identical off Windows, where
        // `MAIN_SEPARATOR` is `/` and nothing is rewritten.
        Ok(rel) => format!(".{}{}", std::path::MAIN_SEPARATOR, display_path(rel)),
        Err(_) => display_path(path),
    }
}

/// replaces the `~` directory ([`env::TILDE_HOME`]) in a string with "~", generally used to clean
/// up output after it is rendered
pub fn replace_paths_in_string<S: Display>(input: S) -> String {
    let home = env::TILDE_HOME.to_string_lossy().to_string();
    // `/` as `~` would turn every separator into a `~`
    if Path::new(&home).parent().is_none() {
        return input.to_string();
    }
    input.to_string().replace(&home, "~")
}

/// replaces "~" with the `~` directory: `$HOME`, or `MISE_TILDE_HOME` ([`env::TILDE_HOME`])
///
/// The remainder is re-joined one component at a time rather than pushed as a
/// single slice. `Path::strip_prefix` returns a raw subslice of the input — it
/// trims the remainder's leading/trailing separators but leaves interior ones
/// untouched — so `HOME.join(rest)` only prepends a separator. On Windows that
/// made `~/.local/share/mise` expand to `C:\Users\me\.local/share/mise`, and
/// since `MISE_DATA_DIR` flows into `dirs::DATA`/`INSTALLS`, that mixed-separator
/// path surfaced verbatim in `mise where`, `mise which`, `mise ls --json`,
/// `mise bin-paths`, shims, and error messages.
///
/// Rebuilding from `components()` also folds redundant separators and `.`
/// segments; `..` is preserved. On unix the result is byte-identical to the old
/// behavior for any ordinary input.
///
/// Paths without a `~/` prefix are returned unchanged: a user-supplied
/// `C:/mise/data` stays exactly as typed. This is a tilde expander, not a path
/// normalizer — one caller passes glob patterns through it
/// (`config::expand_task_include`).
pub fn replace_path<P: AsRef<Path>>(path: P) -> PathBuf {
    let path = path.as_ref();
    match path.strip_prefix("~/") {
        Ok(rest) => {
            let mut expanded = dirs::TILDE_HOME.to_path_buf();
            for component in rest.components() {
                expanded.push(component.as_os_str());
            }
            expanded
        }
        Err(_) => path.to_path_buf(),
    }
}

/// Compare two paths for filesystem equivalence, taking platform conventions
/// into account. macOS volumes (HFS+/APFS) and Windows volumes are
/// case-insensitive by default, so a byte-equal comparison can fail when
/// inputs differ only by case (e.g. `/Users/Foo/...` vs `/Users/foo/...`
/// when `$HOME` is mixed-case in the user's environment but the resolved
/// path uses a different case).
///
/// On case-insensitive platforms, comparison is done over `Path::components()`
/// with each component lowercased — this also folds trailing slashes,
/// redundant separators, and (on Windows) `/` vs `\` since `Path::components`
/// treats both as separators.
///
/// This is the right comparator for "is this PATH entry the shims
/// directory?" checks, where a false negative leads to mise's shim being
/// inherited by a child process and recursing infinitely.
pub fn paths_eq(a: &Path, b: &Path) -> bool {
    #[cfg(any(windows, target_os = "macos"))]
    {
        let normalize =
            |c: std::path::Component<'_>| c.as_os_str().to_string_lossy().to_lowercase();
        a.components()
            .map(normalize)
            .eq(b.components().map(normalize))
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        a == b
    }
}

/// Compare configured storage paths by both platform-aware spelling and
/// resolved filesystem identity. The latter matters when distributions
/// deliberately point user and system storage at the same directory through
/// different symlinks.
pub fn storage_paths_eq(a: &Path, b: &Path) -> bool {
    paths_eq(a, b) || same_file(a, b)
}

pub fn touch_file(file: &Path) -> Result<()> {
    if !file.exists() {
        create(file)?;
        return Ok(());
    }
    trace!("touch_file {}", file.display());
    let now = SystemTime::now();
    set_times(file, Some(now), Some(now))
        .wrap_err_with(|| format!("failed to touch file: {}", display_path(file)))
}

pub fn touch_dir(dir: &Path) -> Result<()> {
    trace!("touch {}", dir.display());
    let now = SystemTime::now();
    set_times(dir, Some(now), Some(now))
        .wrap_err_with(|| format!("failed to touch dir: {}", display_path(dir)))
}

/// Sets `path`'s access and modification times, following symlinks. A `None` time is left as
/// it is. Only the right to write attributes is needed, so on Windows this works on a directory
/// and on a read-only file (git's `.git/objects` files in a zipped checkout, for one), which a
/// write handle would refuse with "Access is denied".
pub fn set_times(
    path: &Path,
    accessed: Option<SystemTime>,
    modified: Option<SystemTime>,
) -> std::io::Result<()> {
    set_path_times(path, accessed, modified, true)
}

/// Like [`set_times`], but sets a symlink's own times and leaves its target alone.
pub fn set_symlink_times(
    path: &Path,
    accessed: Option<SystemTime>,
    modified: Option<SystemTime>,
) -> std::io::Result<()> {
    set_path_times(path, accessed, modified, false)
}

#[cfg(unix)]
fn set_path_times(
    path: &Path,
    accessed: Option<SystemTime>,
    modified: Option<SystemTime>,
    follow: bool,
) -> std::io::Result<()> {
    use nix::sys::stat::{UtimensatFlags, utimensat};
    use nix::sys::time::TimeSpec;

    fn spec(time: Option<SystemTime>) -> TimeSpec {
        match time.map(|time| time.duration_since(SystemTime::UNIX_EPOCH)) {
            None => TimeSpec::UTIME_OMIT,
            Some(Ok(after)) => TimeSpec::from_duration(after),
            Some(Err(before)) => -TimeSpec::from_duration(before.duration()),
        }
    }
    let flag = if follow {
        UtimensatFlags::FollowSymlink
    } else {
        UtimensatFlags::NoFollowSymlink
    };
    utimensat(
        nix::fcntl::AT_FDCWD,
        path,
        &spec(accessed),
        &spec(modified),
        flag,
    )?;
    Ok(())
}

#[cfg(windows)]
fn set_path_times(
    path: &Path,
    accessed: Option<SystemTime>,
    modified: Option<SystemTime>,
    follow: bool,
) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_WRITE_ATTRIBUTES,
    };

    let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
    if !follow {
        flags |= FILE_FLAG_OPEN_REPARSE_POINT;
    }
    let file = fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(flags)
        .open(path)?;
    let mut times = fs::FileTimes::new();
    if let Some(accessed) = accessed {
        times = times.set_accessed(accessed);
    }
    if let Some(modified) = modified {
        times = times.set_modified(modified);
    }
    file.set_times(times)
}

/// Synchronizes a directory to disk, ensuring that filesystem metadata changes
/// (such as file creations or deletions) are persisted.
///
/// This is important after operations like removing files to ensure the changes
/// are immediately visible to other processes, e.g. to avoid race conditions.
///
/// # Platform-specific behavior
///
/// - **Unix/Linux**: Performs an fsync on the directory file descriptor, which
///   ensures directory metadata (like file listings) is written to disk.
/// - **Windows**: Not implemented (no-op).
///
/// # Errors
///
/// On Unix systems, returns an error if the directory cannot be opened or synced.
/// On Windows, always succeeds.
#[cfg(unix)]
pub fn sync_dir<P: AsRef<Path>>(path: P) -> Result<()> {
    let path = path.as_ref();
    trace!("sync {}", display_path(path));
    let dir = File::open(path)
        .wrap_err_with(|| format!("failed to open dir for sync: {}", display_path(path)))?;
    dir.sync_all()
        .wrap_err_with(|| format!("failed to sync dir: {}", display_path(path)))
}

#[cfg(windows)]
pub fn sync_dir<P: AsRef<Path>>(_path: P) -> Result<()> {
    // Not implemented on Windows
    Ok(())
}

pub fn modified_duration(path: &Path) -> Result<Duration> {
    let metadata = path.metadata()?;
    let modified = metadata.modified()?;
    let duration = modified.elapsed().unwrap_or_default();
    Ok(duration)
}

pub fn find_up<FN: AsRef<str>>(from: &Path, filenames: &[FN]) -> Option<PathBuf> {
    let mut current = from.to_path_buf();
    loop {
        for filename in filenames {
            let path = current.join(filename.as_ref());
            if path.exists() {
                return Some(path);
            }
        }
        if !current.pop() {
            return None;
        }
    }
}

/// Names of the directories in `dir`, including links that lead to one. A link whose target is
/// gone is dropped: it is not a directory a caller can read a plugin, a cached download or another
/// version manager's install out of. (Version listing keeps those; it has its own scan.)
pub fn dir_subdirs(dir: &Path) -> Result<BTreeSet<String>> {
    let mut output = Default::default();

    if !dir.exists() {
        return Ok(output);
    }

    for entry in dir.read_dir()? {
        let entry = entry?;
        // `entry.file_type()` describes the entry itself; `entry.path().is_dir()` resolves it.
        let ft = entry.file_type()?;
        if ft.is_dir() || (ft.is_symlink() && entry.path().is_dir()) {
            // A name that is not UTF-8 cannot name a plugin, tool or version, so skip it.
            if let Ok(name) = entry.file_name().into_string() {
                output.insert(name);
            }
        }
    }

    Ok(output)
}

pub fn ls(dir: &Path) -> Result<BTreeSet<PathBuf>> {
    let mut output = Default::default();

    if !dir.is_dir() {
        return Ok(output);
    }

    for entry in dir.read_dir()? {
        let entry = entry?;
        output.insert(entry.path());
    }

    Ok(output)
}

#[cfg(unix)]
pub fn make_symlink(target: &Path, link: &Path) -> Result<(PathBuf, PathBuf)> {
    trace!("ln -sf {} {}", target.display(), link.display());
    // Create the symlink at a unique temporary name in the same directory, then
    // atomically rename it over `link`. rename(2) replaces an existing path in a
    // single step, so concurrent mise processes racing to create the same link all
    // succeed (last writer wins) instead of one failing with EEXIST — which showed
    // up as spurious "failed to ln -sf ...: File exists (os error 17)" warnings
    // when several mise invocations start at once (e.g. spawning a git worktree,
    // #10292). Approach based on the closed PR #9701.
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let file_name = link
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("symlink");
    let tmp = link.with_file_name(format!(
        ".{file_name}.tmp.{}.{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_file(&tmp);
    symlink(target, &tmp)
        .wrap_err_with(|| format!("failed to ln -sf {} {}", target.display(), link.display()))?;
    if let Err(err) = fs::rename(&tmp, link) {
        let _ = fs::remove_file(&tmp);
        return Err(err)
            .wrap_err_with(|| format!("failed to ln -sf {} {}", target.display(), link.display()));
    }
    Ok((target.to_path_buf(), link.to_path_buf()))
}

#[cfg(unix)]
pub fn make_symlink_or_copy(target: &Path, link: &Path) -> Result<()> {
    make_symlink(target, link)?;
    Ok(())
}

#[cfg(windows)]
pub fn make_symlink_or_copy(target: &Path, link: &Path) -> Result<()> {
    copy(target, link)?;
    Ok(())
}

#[cfg(windows)]
pub fn is_unc_path(path: &Path) -> bool {
    matches!(
        path.components().next(),
        Some(std::path::Component::Prefix(prefix))
            if matches!(
                prefix.kind(),
                std::path::Prefix::UNC(..) | std::path::Prefix::VerbatimUNC(..)
            )
    )
}

#[cfg(windows)]
fn create_windows_unc_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(target, link).map_err(|err| {
        if err.kind() == std::io::ErrorKind::PermissionDenied {
            std::io::Error::new(
                err.kind(),
                format!(
                    "{err}. Creating directory symlinks on Windows may require administrator privileges or Developer Mode"
                ),
            )
        } else {
            err
        }
    })
}

/// Create a directory link without replacing an entry that already exists.
#[cfg(unix)]
pub fn create_dir_link(target: &Path, link: &Path) -> std::io::Result<()> {
    symlink(target, link)
}

/// Create a directory link without replacing an entry that already exists.
#[cfg(windows)]
pub fn create_dir_link(target: &Path, link: &Path) -> std::io::Result<()> {
    if is_unc_path(target) {
        return create_windows_unc_symlink(target, link);
    }
    let existed = fs::symlink_metadata(link).is_ok();
    let result = junction::create(target, link);
    // `junction::create` makes the directory before it sets the reparse point,
    // so a later failure (a target too long for the reparse buffer) leaves a
    // plain directory that would pass for an installed version. Remove only what
    // this call created, and only if it is still an empty plain directory.
    // `AlreadyExists` means `create_dir` itself failed because something else holds the
    // name (another process won the race), so there is nothing of ours to remove.
    if let Err(err) = &result
        && err.kind() != std::io::ErrorKind::AlreadyExists
        && !existed
        && junction::get_target(link).is_err()
    {
        let _ = fs::remove_dir(link);
    }
    result
}

#[cfg(windows)]
pub fn make_symlink(target: &Path, link: &Path) -> Result<(PathBuf, PathBuf)> {
    if let Err(err) = create_dir_link(target, link) {
        if err.kind() == std::io::ErrorKind::AlreadyExists {
            remove_symlink_or_junction(link)?;
            create_dir_link(target, link)
        } else {
            Err(err)
        }
    } else {
        Ok(())
    }
    .wrap_err_with(|| format!("failed to ln -sf {} {}", target.display(), link.display()))?;
    Ok((target.to_path_buf(), link.to_path_buf()))
}

/// Recreates a symlink the user made, keeping `target` as recorded.
///
/// [`make_symlink`] is for mise's own directory links: on Windows it writes a junction, which
/// can only point at a directory and resolves a relative target against the current directory.
/// This writes a symbolic link instead. Nothing may exist at `link`.
#[cfg(unix)]
pub fn restore_symlink(target: &Path, link: &Path) -> Result<()> {
    make_symlink(target, link)?;
    Ok(())
}

/// Windows links are typed: a directory link when `target` is a directory now, else a file
/// link. A caller that may write the target afterwards calls [`retype_symlink`] once it has.
#[cfg(windows)]
pub fn restore_symlink(target: &Path, link: &Path) -> Result<()> {
    // Windows does not resolve a relative link target written with `/`
    let native = PathBuf::from(target.to_string_lossy().replace('/', "\\"));
    let is_dir = resolve_relative_link_target(link, native).is_dir();
    restore_symlink_as(target, link, is_dir)
}

/// [`restore_symlink`], as a directory link or a file link.
#[cfg(windows)]
fn restore_symlink_as(target: &Path, link: &Path, is_dir: bool) -> Result<()> {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    use windows_sys::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD;

    // Windows does not resolve a relative link target written with `/`
    let target = PathBuf::from(target.to_string_lossy().replace('/', "\\"));
    let result = if is_dir {
        symlink_dir(&target, link)
    } else {
        symlink_file(&target, link)
    };
    let Err(err) = result else {
        return Ok(());
    };
    let denied = err.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD as i32);
    // an absolute directory target reads back the same from a junction, which needs no privilege
    if denied && is_dir && target.is_absolute() && !is_unc_path(&target) {
        make_symlink(&target, link)?;
        return Ok(());
    }
    let hint = if denied {
        ". Creating symlinks on Windows requires Developer Mode or an elevated shell"
    } else {
        ""
    };
    Err(err).wrap_err_with(|| {
        format!(
            "failed to link {} to {}{hint}",
            display_path(link),
            display_path(&target)
        )
    })
}

/// Puts a link to `target` at `link`, replacing a file or link there. The new link is made
/// beside `link` first, so a failure to create it leaves what was there, and a process that
/// stops between removing and renaming leaves a trace: see [`symlink_was_interrupted`].
pub fn replace_symlink(target: &Path, link: &Path) -> Result<()> {
    let before = fs::read_link(link).ok();
    let staged = unused_staged_symlink_path(link);
    restore_symlink(target, &staged)?;
    // only now: an earlier trace must outlast a failure to make this one
    for earlier in staged_symlinks(link) {
        if earlier != staged {
            let _ = remove_symlink_or_junction(&earlier);
        }
    }
    let replaced = (|| {
        // the path is opened again below: keep a link that has changed since
        if fs::read_link(link).ok() != before {
            bail!("link changed while being recreated: {}", display_path(link));
        }
        // Windows cannot rename over a directory link, nor a directory link over a file
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileTypeExt;
            let staged_is_dir = fs::symlink_metadata(&staged)?.file_type().is_symlink_dir();
            if let Ok(meta) = fs::symlink_metadata(link) {
                if meta.is_symlink() {
                    remove_symlink_or_junction(link)?;
                } else if staged_is_dir && meta.is_file() {
                    remove_file(link)?;
                }
            }
        }
        rename(&staged, link)
            .wrap_err_with(|| format!("failed to recreate link: {}", display_path(link)))
    })();
    if replaced.is_err() {
        // put back what was there, so that recovery still finds the prior state; a path left
        // empty keeps the staged link as the trace
        let kept = fs::symlink_metadata(link).is_ok()
            || before
                .as_deref()
                .is_some_and(|before| restore_symlink(before, link).is_ok());
        if kept {
            remove_staged_symlinks(link);
        }
    }
    replaced
}

// a hash, not the name itself: a name near the length limit leaves no room to add to it
fn staged_symlink_prefix(link: &Path) -> String {
    let name = crate::hash::hash_to_str(&link.file_name());
    format!(".mise-link-{name}-")
}

/// Where this process first tries to make the replacement for `link`.
pub fn staged_symlink_path(link: &Path) -> PathBuf {
    numbered_staged_symlink_path(link, std::process::id())
}

fn numbered_staged_symlink_path(link: &Path, number: u32) -> PathBuf {
    link.with_file_name(format!("{}{number}", staged_symlink_prefix(link)))
}

fn unused_staged_symlink_path(link: &Path) -> PathBuf {
    let mut number = std::process::id();
    loop {
        let path = numbered_staged_symlink_path(link, number);
        if fs::symlink_metadata(&path).is_err() {
            return path;
        }
        number = number.wrapping_add(1);
    }
}

fn staged_symlinks(link: &Path) -> Vec<PathBuf> {
    let prefix = staged_symlink_prefix(link);
    let Some(entries) = link.parent().and_then(|dir| fs::read_dir(dir).ok()) else {
        return vec![];
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix(&prefix))
                .is_some_and(|number| number.parse::<u32>().is_ok())
        })
        .map(|entry| entry.path())
        .collect()
}

/// Fails when a link to `target` cannot be made at `link`, by making one beside it. For a
/// caller that has to clear the way first.
pub fn check_symlink_creation(target: &Path, link: &Path) -> Result<()> {
    // not a staged name: a probe left behind must not look like an interrupted replacement
    let prefix = staged_symlink_prefix(link);
    let probe = link.with_file_name(format!("{prefix}probe-{}", std::process::id()));
    restore_symlink(target, &probe)?;
    remove_symlink_or_junction(&probe)?;
    Ok(())
}

/// Whether [`replace_symlink`] stopped partway through replacing `link`, which tells a path it
/// left empty from one that was deleted.
pub fn symlink_was_interrupted(link: &Path) -> bool {
    !staged_symlinks(link).is_empty()
}

/// Removes what an interrupted [`replace_symlink`] left beside `link`.
pub fn remove_staged_symlinks(link: &Path) {
    for staged in staged_symlinks(link) {
        let _ = remove_symlink_or_junction(&staged);
    }
}

/// Recreates the link at `link` when its kind no longer suits its target: one written before
/// the directory it points at is a file link, which Windows cannot traverse. Does nothing for
/// anything else, a missing target included.
#[cfg(windows)]
pub fn retype_symlink(link: &Path) -> Result<()> {
    if symlink_needs_retype(link) {
        let target = fs::read_link(link)
            .wrap_err_with(|| format!("failed to read link: {}", display_path(link)))?;
        replace_symlink(&target, link)?;
    } else if symlink_was_interrupted(link) && fs::symlink_metadata(link).is_err() {
        // an earlier attempt failed, which a later pass must not take for success
        bail!("link was left missing: {}", display_path(link));
    }
    Ok(())
}

#[cfg(unix)]
pub fn retype_symlink(_link: &Path) -> Result<()> {
    Ok(())
}

/// Whether [`retype_symlink`] would recreate `link`.
#[cfg(windows)]
pub fn symlink_needs_retype(link: &Path) -> bool {
    use std::os::windows::fs::FileTypeExt;

    let Ok(file_type) = fs::symlink_metadata(link).map(|meta| meta.file_type()) else {
        return false;
    };
    if !file_type.is_symlink() {
        return false;
    }
    fs::read_link(link)
        .and_then(|target| fs::metadata(resolve_relative_link_target(link, target)))
        .is_ok_and(|meta| meta.is_dir() != file_type.is_symlink_dir())
}

#[cfg(unix)]
pub fn symlink_needs_retype(_link: &Path) -> bool {
    false
}

#[cfg(windows)]
pub fn make_symlink_or_file(target: &Path, link: &Path) -> Result<()> {
    trace!("ln -sf {} {}", target.display(), link.display());
    if link.is_file() || link.is_symlink() {
        // remove existing file if exists
        fs::remove_file(link)?;
    }
    xx::file::write(link, target.to_string_lossy().to_string())?;
    Ok(())
}

pub fn resolve_symlink(link: &Path) -> Result<Option<PathBuf>> {
    // Windows aliases created before runtime links became junctions are plain
    // files holding the target path, so both forms are read here.
    // One look at the path answers both questions: what is not a link is
    // what following it would find.
    let file_type = link.symlink_metadata().ok().map(|m| m.file_type());
    if file_type.is_some_and(|t| t.is_symlink()) {
        Ok(Some(fs::read_link(link)?))
    } else if let Some(target) = junction_target(link) {
        Ok(Some(target))
    } else if file_type.is_some_and(|t| t.is_file()) {
        Ok(Some(fs::read_to_string(link)?.into()))
    } else {
        Ok(None)
    }
}

#[cfg(windows)]
fn junction_target(link: &Path) -> Option<PathBuf> {
    junction::get_target(link).ok()
}

#[cfg(not(windows))]
fn junction_target(_link: &Path) -> Option<PathBuf> {
    None
}

/// Links `link` to the directory `target` (a relative target is taken from
/// `link`'s parent) for a runtime alias such as `installs/node/latest`.
///
/// On Windows this is a real junction, which tools that enumerate the path
/// (IDE SDK selectors) can follow; it never falls back to a text file. A failure
/// is returned so the caller can warn and carry on without the link.
#[cfg(unix)]
pub fn make_dir_link(target: &Path, link: &Path) -> Result<()> {
    make_symlink(target, link)?;
    Ok(())
}

#[cfg(windows)]
pub fn make_dir_link(target: &Path, link: &Path) -> Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let target = resolve_relative_link_target(link, target.to_path_buf());
    let target = target.absolutize()?.into_owned();
    if fs::symlink_metadata(link).is_err() {
        match make_symlink(&target, link) {
            Ok(_) => return Ok(()),
            // Something else made the slot in the meantime: replace it below.
            Err(_) if fs::symlink_metadata(link).is_ok() => {}
            Err(err) => return Err(err),
        }
    }
    // Replacing a link: build the new one beside it first, so a failure to
    // create it leaves the working link in place instead of an empty slot.
    let name = link.file_name().and_then(|n| n.to_str()).unwrap_or("link");
    let tmp = link.with_file_name(format!(
        ".{name}.tmp.{}.{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    make_symlink(&target, &tmp)?;
    // What the link pointed at, to put it back if the swap cannot be completed.
    let previous = resolve_symlink(link)
        .ok()
        .flatten()
        .map(|old| resolve_relative_link_target(link, old));
    let swapped = remove_dir_link(link).and_then(|()| {
        // `rename` retries the transient locks antivirus and the OS put on a fresh entry.
        rename(&tmp, link)
    });
    if swapped.is_err() {
        let _ = remove_symlink_or_junction(&tmp);
        if let Some(previous) = previous
            && fs::symlink_metadata(link).is_err()
        {
            let _ = make_symlink(&previous, link);
        }
    }
    swapped
}

/// Removes a link made by [`make_dir_link`], or an older text-file alias.
#[cfg(unix)]
pub fn remove_dir_link(link: &Path) -> Result<()> {
    if link.is_symlink() || link.is_file() {
        remove_file(link)?;
    }
    Ok(())
}

#[cfg(windows)]
pub fn remove_dir_link(link: &Path) -> Result<()> {
    if is_symlink_or_junction(link) {
        remove_symlink_or_junction(link)
    } else if link.is_file() {
        remove_file(link)
    } else {
        Ok(())
    }
}

pub fn is_symlink_to(link: &Path, target: &Path) -> bool {
    is_symlink_or_junction(link) && same_file::is_same_file(link, target).unwrap_or(false)
}

#[cfg(unix)]
pub fn is_symlink_or_junction(path: &Path) -> bool {
    path.is_symlink()
}

#[cfg(windows)]
pub fn is_symlink_or_junction(path: &Path) -> bool {
    path.is_symlink() || junction::get_target(path).is_ok()
}

#[cfg(unix)]
pub fn make_symlink_or_file(target: &Path, link: &Path) -> Result<()> {
    make_symlink(target, link)?;
    Ok(())
}

pub fn is_symlink_target_within(link: &Path, root: &Path) -> Result<bool> {
    let Some(target) = dir_link_target(link)? else {
        return Ok(false);
    };
    let target = target.absolutize()?;
    let root = root.absolutize()?;
    Ok(path_starts_with(&target, &root))
}

#[cfg(unix)]
fn path_starts_with(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

/// Whether `a` and `b` are spelled the same. Paths that differ only in case are different
/// paths on Unix.
#[cfg(unix)]
pub fn same_path_ignoring_case(a: &Path, b: &Path) -> bool {
    a == b
}

/// Whether `a` and `b` are spelled the same apart from letter case, compared the way Windows
/// compares file names: ordinal, so code points it keeps distinct (the Kelvin sign and `K`)
/// stay distinct.
#[cfg(windows)]
pub fn same_path_ignoring_case(a: &Path, b: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};

    if a == b {
        return true;
    }
    let a = a.as_os_str().encode_wide().collect::<Vec<_>>();
    let b = b.as_os_str().encode_wide().collect::<Vec<_>>();
    let (Ok(a_len), Ok(b_len)) = (i32::try_from(a.len()), i32::try_from(b.len())) else {
        return false;
    };
    unsafe { CompareStringOrdinal(a.as_ptr(), a_len, b.as_ptr(), b_len, 1) == CSTR_EQUAL }
}

#[cfg(windows)]
fn path_starts_with(path: &Path, root: &Path) -> bool {
    if path.starts_with(root) {
        return true;
    }

    let root_component_count = root.components().count();
    let root = root.components().collect::<PathBuf>();
    let candidate = path
        .components()
        .take(root_component_count)
        .collect::<PathBuf>();
    if candidate.components().count() != root_component_count {
        return false;
    }

    if !same_path_ignoring_case(&candidate, &root) {
        return false;
    }

    match same_file::is_same_file(&candidate, &root) {
        Ok(same) => same,
        Err(_) => dangling_paths_share_case_insensitive_parent(&candidate, &root),
    }
}

/// Whether `a` and `b` name the same location. Paths that differ only in case are different
/// paths on Unix.
#[cfg(unix)]
pub fn same_location_ignoring_case(a: &Path, b: &Path) -> bool {
    a == b
}

/// Whether `a` and `b`, spelled the same apart from letter case, name the same location: the
/// same file in a directory that ignores case when they exist, and otherwise the same place in
/// such a directory. A directory marked case-sensitive can hold `foo` and `Foo` as two files,
/// or as two hard links to one.
#[cfg(windows)]
pub fn same_location_ignoring_case(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if !same_path_ignoring_case(a, b) {
        return false;
    }
    match same_file::is_same_file(a, b) {
        // two hard links can be one file under names a case-sensitive directory tells apart
        Ok(same) => same && !respelled_in_case_sensitive_dir(a, b),
        Err(_) => dangling_paths_share_case_insensitive_parent(a, b),
    }
}

/// Whether a component that `a` and `b` spell differently sits in a directory marked
/// case-sensitive, where the two spellings are two names. Only the directories holding a
/// respelled component matter: `C:\Work\sensitive\x` and `C:\WORK\sensitive\x` are one file
/// when `C:\` ignores case, whatever `sensitive` is marked.
#[cfg(windows)]
fn respelled_in_case_sensitive_dir(a: &Path, b: &Path) -> bool {
    let mut dir = PathBuf::new();
    for (in_a, in_b) in a.components().zip(b.components()) {
        if in_a != in_b
            && !dir.as_os_str().is_empty()
            && directory_is_case_sensitive(&dir) == Some(true)
        {
            return true;
        }
        dir.push(in_a);
    }
    false
}

#[cfg(windows)]
fn dangling_paths_share_case_insensitive_parent(path: &Path, root: &Path) -> bool {
    let Some((path_parent, path_missing_components)) = nearest_existing_directory(path) else {
        return false;
    };
    let Some((root_parent, root_missing_components)) = nearest_existing_directory(root) else {
        return false;
    };

    path_missing_components == root_missing_components
        && same_file::is_same_file(&path_parent, &root_parent).unwrap_or(false)
        && directory_is_case_sensitive(&path_parent) == Some(false)
}

#[cfg(windows)]
fn nearest_existing_directory(path: &Path) -> Option<(PathBuf, usize)> {
    let mut path = path;
    let mut missing_components = 0;
    loop {
        match fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => {
                return Some((path.to_path_buf(), missing_components));
            }
            Ok(_) => return None,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                path = path.parent()?;
                missing_components += 1;
            }
            Err(_) => return None,
        }
    }
}

/// The volume serial number and file index of `path`, a file or a directory: the identity a
/// unix inode gives. With `follow_links` it is the identity of what a symlink or other reparse
/// point leads to, as `fs::metadata` reports, and otherwise of the reparse point itself. NTFS
/// puts a sequence number in the index that changes when the entry is reused, and unlike the
/// creation time, which NTFS hands a name deleted and made again within seconds ("tunneling"),
/// it differs for a file moved into place.
#[cfg(windows)]
pub fn windows_file_id(path: &Path, follow_links: bool) -> Option<(u32, u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        GetFileInformationByHandle,
    };
    let flags = if follow_links {
        FILE_FLAG_BACKUP_SEMANTICS
    } else {
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
    };
    let handle = fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(flags)
        .open(path)
        .ok()?;
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: the handle is open for as long as `handle` lives, and `info` is written in full when
    // the call succeeds
    if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return None;
    }
    let info = unsafe { info.assume_init() };
    Some((
        info.dwVolumeSerialNumber,
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

#[cfg(windows)]
fn directory_is_case_sensitive(path: &Path) -> Option<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_CASE_SENSITIVE_INFO, FILE_FLAG_BACKUP_SEMANTICS, FileCaseSensitiveInfo,
        GetFileInformationByHandleEx,
    };
    use windows_sys::Win32::System::SystemServices::FILE_CS_FLAG_CASE_SENSITIVE_DIR;

    let directory = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let mut case_info = FILE_CASE_SENSITIVE_INFO::default();
    let inspected = unsafe {
        GetFileInformationByHandleEx(
            directory.as_raw_handle(),
            FileCaseSensitiveInfo,
            std::ptr::from_mut(&mut case_info).cast(),
            std::mem::size_of::<FILE_CASE_SENSITIVE_INFO>() as u32,
        )
    };
    (inspected != 0).then_some(case_info.Flags & FILE_CS_FLAG_CASE_SENSITIVE_DIR != 0)
}

#[cfg(unix)]
fn dir_link_target(link: &Path) -> Result<Option<PathBuf>> {
    let metadata = match fs::symlink_metadata(link) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err)
                .wrap_err_with(|| format!("failed to inspect link: {}", display_path(link)));
        }
    };
    if !metadata.file_type().is_symlink() {
        return Ok(None);
    }
    let target = fs::read_link(link)
        .wrap_err_with(|| format!("failed to read link: {}", display_path(link)))?;
    Ok(Some(resolve_relative_link_target(link, target)))
}

#[cfg(windows)]
fn dir_link_target(link: &Path) -> Result<Option<PathBuf>> {
    const ERROR_NOT_A_REPARSE_POINT: i32 = 4390;

    let metadata = match fs::symlink_metadata(link) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err)
                .wrap_err_with(|| format!("failed to inspect link: {}", display_path(link)));
        }
    };
    let target = if metadata.file_type().is_symlink() {
        fs::read_link(link)
            .wrap_err_with(|| format!("failed to read link: {}", display_path(link)))?
    } else {
        match junction::get_target(link) {
            Ok(target) => target,
            Err(err)
                if err.kind() == std::io::ErrorKind::NotFound
                    || err.raw_os_error() == Some(ERROR_NOT_A_REPARSE_POINT)
                    || (err.kind() == std::io::ErrorKind::Other
                        && err.raw_os_error().is_none()) =>
            {
                return Ok(None);
            }
            Err(err) => {
                return Err(err).wrap_err_with(|| {
                    format!("failed to inspect junction: {}", display_path(link))
                });
            }
        }
    };
    Ok(Some(resolve_relative_link_target(link, target)))
}

fn resolve_relative_link_target(link: &Path, target: PathBuf) -> PathBuf {
    if target.is_absolute() {
        target
    } else {
        link.parent().unwrap_or(link).join(target)
    }
}

#[cfg(unix)]
pub fn remove_symlink_or_junction(link: &Path) -> Result<()> {
    // POSIX has no standard unlink-by-handle operation, so a concurrent replacement can still
    // occur between this check and remove_file. The latter cannot remove directories; callers
    // must keep the parent directory protected from untrusted writers.
    if dir_link_target(link)?.is_none() {
        bail!("refusing to remove non-link: {}", display_path(link));
    }
    fs::remove_file(link)
        .wrap_err_with(|| format!("failed to remove symlink: {}", display_path(link)))
}

#[cfg(windows)]
pub fn remove_symlink_or_junction(link: &Path) -> Result<()> {
    let link_handle = open_link_for_removal(link)?;
    remove_open_link(link_handle)
        .wrap_err_with(|| format!("failed to remove link or junction: {}", display_path(link)))
}

#[cfg(windows)]
fn open_link_for_removal(link: &Path) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FileAttributeTagInfo, GetFileInformationByHandleEx,
    };
    use windows_sys::Win32::System::SystemServices::{
        IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK,
    };

    let file = fs::OpenOptions::new()
        .access_mode(DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(link)
        .wrap_err_with(|| format!("failed to open link: {}", display_path(link)))?;
    let mut tag_info = FILE_ATTRIBUTE_TAG_INFO::default();
    let inspected = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            std::ptr::from_mut(&mut tag_info).cast(),
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if inspected == 0 {
        return Err(std::io::Error::last_os_error())
            .wrap_err_with(|| format!("failed to inspect link: {}", display_path(link)));
    }
    if !matches!(
        tag_info.ReparseTag,
        IO_REPARSE_TAG_SYMLINK | IO_REPARSE_TAG_MOUNT_POINT
    ) {
        bail!("refusing to remove non-link: {}", display_path(link));
    }
    Ok(file)
}

#[cfg(windows)]
fn remove_open_link(file: File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
    };

    let disposition = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    let removed = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            std::ptr::from_ref(&disposition).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if removed == 0 {
        return Err(std::io::Error::last_os_error());
    }
    drop(file);
    Ok(())
}

#[cfg(unix)]
pub fn is_executable(path: &Path) -> bool {
    if let Ok(metadata) = path.metadata() {
        return metadata.permissions().mode() & 0o111 != 0;
    }
    false
}

#[cfg(windows)]
pub fn is_executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    if has_known_executable_extension(path) {
        return true;
    }
    has_shebang(path)
}

/// How to make `path` count as executable, phrased for the platform the user is on.
///
/// Lives beside [`is_executable`] because it has to track it: the two platforms answer that
/// question by different rules, so the remedy differs too. `chmod +x` is not merely unavailable on
/// Windows — it is the wrong instruction, since the Windows branch never looks at a permission bit.
#[cfg(unix)]
pub fn make_executable_hint(path: &Path) -> String {
    format!("Run: chmod +x {}", display_path(path))
}

#[cfg(windows)]
pub fn make_executable_hint(path: &Path) -> String {
    // A shebang the file already carries, in an encoding `has_shebang` reads as bytes and so
    // cannot see. Windows PowerShell 5.1's `>` and `Out-File` write UTF-16LE by default, which
    // makes this the shell that ships with the OS producing a file mise then tells the user to
    // add a shebang to. Naming the encoding is the fix; telling them to add what is already
    // there is not. Said whether or not a shebang is in there, because either way the encoding
    // is what has to change first.
    if let Some(encoding) = utf16_bom(path) {
        return format!(
            "{} is {encoding}. mise reads a shebang as bytes, so save it as UTF-8.",
            display_path(path),
        );
    }
    format!(
        "Add a shebang line to {}, or give it one of these extensions: {}",
        display_path(path),
        // Read from the setting rather than hardcoded: a user who has changed
        // `windows_executable_extensions` would otherwise be told to use extensions mise will not
        // accept from them.
        Settings::get().windows_executable_extensions.join(", ")
    )
}

/// Whether `path` has one of the extensions `windows_executable_extensions`
/// lists, which [`is_executable`] counts as executable on Windows. On every
/// host, so that `mise lock` can lay out a Windows install as Windows would.
pub fn has_known_executable_extension(path: &Path) -> bool {
    path.extension().map_or(
        Settings::get()
            .windows_executable_extensions
            .contains(&String::new()),
        |ext| {
            if let Some(str_val) = ext.to_str() {
                return Settings::get()
                    .windows_executable_extensions
                    .contains(&str_val.to_lowercase().to_string());
            }
            false
        },
    )
}

/// Check if a file starts with a shebang (#!), allowing for a leading UTF-8 byte-order mark.
///
/// Reads only the first 5 bytes to minimize I/O during task discovery: two for the `#!`, plus
/// three for a mark in front of it. Reading just the two saw `EF BB` and answered "no shebang",
/// which on Windows is the whole of [`is_executable`] for an extensionless file -- so a task
/// written by `Out-File -Encoding utf8` disappeared from `mise tasks` with no diagnostic, while
/// the same file on unix was a task because there the execute bit decides.
///
/// A `read_exact` here would fail outright on a file shorter than the buffer, so read what is
/// available instead. A UTF-16 mark is deliberately not accepted: no interpreter mise dispatches
/// to can run a UTF-16 script, so treating one as a task would only trade silence for a
/// confusing failure at exec time.
pub fn has_shebang(path: &Path) -> bool {
    std::fs::File::open(path)
        .and_then(|f| {
            use std::io::Read;
            let mut buf = Vec::with_capacity(UTF8_BOM_BYTES.len() + 2);
            f.take((UTF8_BOM_BYTES.len() + 2) as u64)
                .read_to_end(&mut buf)?;
            let bytes = buf.strip_prefix(UTF8_BOM_BYTES.as_slice()).unwrap_or(&buf);
            Ok(bytes.starts_with(b"#!"))
        })
        .unwrap_or(false)
}

/// Extensions `std::process::Command` can start from a path alone on Windows: `exe` and `com`
/// natively, `bat` and `cmd` because std routes those through cmd.exe with escaped arguments.
/// Anything else needs an interpreter named for it — `pwsh -File` for a `.ps1`,
/// `cscript` for a `.vbs`, whatever a shebang asks for.
///
/// A fixed list on purpose. It describes what the OS can start, which
/// `windows_executable_extensions` has no say over: that setting decides what mise *treats* as
/// executable. Deriving it the other way round — subtracting known interpreter-only extensions
/// from the setting — happened to be right for the default list and wrong for any other, since a
/// user who added `sh` or `py` was then answered "yes, `CreateProcess` can start this" and the
/// task died with "not a valid Win32 application" instead of using its shebang.
///
/// `pub(crate)` so `task::task_executor` can assert that `shell_from_extension` names an
/// interpreter for every default extension this list excludes.
#[cfg(windows)]
pub const OS_LAUNCHABLE_EXTENSIONS: [&str; 4] = ["exe", "com", "bat", "cmd"];

/// Whether the OS can start a file with this extension without an interpreter.
///
/// Compared case-insensitively, the way [`has_known_executable_extension`] does: Windows
/// extensions are not case-sensitive, so `PIPX.PS1` is the same file as `pipx.ps1`.
#[cfg(windows)]
pub fn os_can_launch_extension(ext: &str) -> bool {
    OS_LAUNCHABLE_EXTENSIONS
        .iter()
        .any(|known| ext.eq_ignore_ascii_case(known))
}

/// Check if a file can be executed directly by the OS without a shell wrapper.
/// On Unix, this checks the executable permission bit.
/// On Windows, it takes both questions in turn: does mise treat this extension as executable
/// (`windows_executable_extensions`, which a user may narrow), and can the OS actually start it
/// ([`OS_LAUNCHABLE_EXTENSIONS`], which a user may not widen)?
///
/// Distinct from [`is_executable`], which on Windows deliberately also accepts a
/// shebang-only file. Callers that hand the path to `Command::new` need this one:
/// `CreateProcess` can run `.exe`/`.com`/`.cmd`/`.bat`, but not a `.ps1`, a `.vbs`,
/// or a script that only carries a shebang.
///
/// Note that on Windows this never touches the filesystem — it is pure extension
/// inspection, so it answers true for a `foo.exe` that does not exist. `is_executable`
/// checks `is_file()` inline; this one does not. A lookup that walks candidate paths must
/// compose the two, which is what [`is_spawnable`] does.
pub fn can_execute_directly(path: &Path) -> bool {
    #[cfg(windows)]
    {
        has_known_executable_extension(path)
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(os_can_launch_extension)
    }
    #[cfg(not(windows))]
    {
        is_executable(path)
    }
}

/// True when the OS will accept `path` as the program argument of a spawn.
pub fn is_spawnable(path: &Path) -> bool {
    if cfg!(windows) && !path.is_file() {
        return false;
    }
    can_execute_directly(path)
}

#[cfg(unix)]
pub fn make_executable<P: AsRef<Path>>(path: P) -> Result<()> {
    trace!("chmod +x {}", display_path(&path));
    let path = path.as_ref();
    let mut perms = path.metadata()?.permissions();
    let mode = executable_mode(perms.mode());
    // A chmod fails on a read-only filesystem even when it would change nothing.
    if mode == perms.mode() {
        return Ok(());
    }
    perms.set_mode(mode);
    fs::set_permissions(path, perms)
        .wrap_err_with(|| format!("failed to chmod +x: {}", display_path(path)))?;
    Ok(())
}

/// Add execute bits along with the matching read bits.
///
/// A file that only receives the execute bits (`mode | 0o111`) can end up executable but not
/// readable (e.g. a `0o600` tempfile becomes `0o711`). For interpreted executables like PHP PHARs
/// the interpreter must be able to *read* the file, so any class that gains execute must also gain
/// read. See https://github.com/jdx/mise/discussions/11108.
#[cfg(unix)]
fn executable_mode(mode: u32) -> u32 {
    mode | 0o111 | 0o444
}

#[cfg(windows)]
pub fn make_executable<P: AsRef<Path>>(_path: P) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
pub async fn make_executable_async<P: AsRef<Path>>(path: P) -> Result<()> {
    trace!("chmod +x {}", display_path(&path));
    let path = path.as_ref();
    let mut perms = path.metadata()?.permissions();
    perms.set_mode(executable_mode(perms.mode()));
    tokio::fs::set_permissions(path, perms)
        .await
        .wrap_err_with(|| format!("failed to chmod +x: {}", display_path(path)))
}

#[cfg(windows)]
pub async fn make_executable_async<P: AsRef<Path>>(_path: P) -> Result<()> {
    Ok(())
}

/// A ceiling path as given, with `~` expanded, and its target when it goes
/// through a symlink. The directories `all_dirs` walks come from the current
/// directory, which the kernel reports with symlinks resolved, so a ceiling
/// written through a symlink would never match one of them.
pub fn ceiling_path_forms(path: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    let path = replace_path(path);
    // dunce leaves out the `\\?\` prefix std adds on Windows, which the ancestors
    // of the current directory never have.
    let resolved = dunce::canonicalize(&path).ok().filter(|p| *p != path);
    std::iter::once(path).chain(resolved)
}

pub fn all_dirs<P: AsRef<Path>>(
    start_dir: P,
    ceiling_dirs: &HashSet<PathBuf>,
) -> Result<Vec<PathBuf>> {
    trace!(
        "file::all_dirs Collecting all ancestors of {} until ceiling {:?}",
        display_path(&start_dir),
        ceiling_dirs
    );
    Ok(start_dir
        .as_ref()
        .ancestors()
        .map_while(|p| {
            // A start directory std canonicalized on Windows begins with `\\?\`, which
            // `ceiling_path_forms` leaves out.
            if ceiling_dirs.contains(p) || ceiling_dirs.contains(dunce::simplified(p)) {
                debug!(
                    "file::all_dirs Reached ceiling directory: {}",
                    display_path(p)
                );
                None
            } else {
                trace!(
                    "file::all_dirs Adding ancestor directory: {}",
                    display_path(p)
                );
                Some(p.to_path_buf())
            }
        })
        .collect())
}

fn is_empty_dir(path: &Path) -> Result<bool> {
    path.read_dir()
        .map(|mut i| i.next().is_none())
        .wrap_err_with(|| format!("failed to read_dir: {}", display_path(path)))
}

fn is_empty_dir_ignore(path: &Path, ignore_files: Vec<&str>) -> Result<bool> {
    path.read_dir()
        .map(|mut i| {
            i.all(|entry| match entry {
                Ok(entry) => ignore_files.iter().any(|ignore_file| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .eq_ignore_ascii_case(ignore_file)
                }),
                Err(_) => false,
            })
        })
        .wrap_err_with(|| format!("failed to read_dir: {}", display_path(path)))
}

type PathFilter = Box<dyn Fn(&Path) -> bool>;

pub struct FindUp {
    current_dir: PathBuf,
    current_dir_filenames: Vec<String>,
    filenames: Vec<String>,
    skip: Option<PathFilter>,
}

impl FindUp {
    pub fn new(from: &Path, filenames: &[String]) -> Self {
        let filenames: Vec<String> = filenames.iter().map(|s| s.to_string()).collect();
        Self {
            current_dir: from.to_path_buf(),
            filenames: filenames.clone(),
            current_dir_filenames: filenames,
            skip: None,
        }
    }

    /// Leaves out the paths `skip` holds for, without looking at them.
    pub fn skipping(mut self, skip: impl Fn(&Path) -> bool + 'static) -> Self {
        self.skip = Some(Box::new(skip));
        self
    }
}

impl Iterator for FindUp {
    type Item = PathBuf;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(filename) = self.current_dir_filenames.pop() {
            let path = self.current_dir.join(filename);
            if !self.skip.as_ref().is_some_and(|skip| skip(&path)) && path.is_file() {
                return Some(path);
            }
        }
        self.current_dir_filenames.clone_from(&self.filenames);
        if crate::testing::active() && self.current_dir == *dirs::HOME {
            return None; // in tests, do not recurse further than ./test
        }
        if !self.current_dir.pop() {
            return None;
        }
        self.next()
    }
}

/// returns the first executable in PATH
/// will not include mise bin paths or other paths added by mise
pub fn which<P: AsRef<Path>>(name: P) -> Option<PathBuf> {
    static CACHE: Lazy<Mutex<HashMap<PathBuf, Option<PathBuf>>>> = Lazy::new(Default::default);

    let name = name.as_ref();
    if let Some(path) = CACHE.lock().unwrap().get(name) {
        return path.clone();
    }
    let path = _which(name, &env::PATH);
    CACHE
        .lock()
        .unwrap()
        .insert(name.to_path_buf(), path.clone());
    path
}

/// Returns the first directly spawnable executable in PATH, expanding configured
/// executable extensions on Windows when `name` has no extension.
pub fn which_spawnable(name: &str) -> Option<PathBuf> {
    _which_spawnable(name, &env::PATH)
}

/// Like [`which_spawnable`], but searching `paths` rather than PATH.
/// For directories that PATH may not list yet, such as one a package manager
/// has just installed into.
pub fn which_spawnable_in(name: &str, paths: &[PathBuf]) -> Option<PathBuf> {
    _which_spawnable(name, paths)
}

fn _which_spawnable(name: &str, paths: &[PathBuf]) -> Option<PathBuf> {
    let names = executable_names(name);
    paths.iter().find_map(|dir| {
        names
            .iter()
            .map(|name| dir.join(name))
            .find(|candidate| is_spawnable(candidate))
    })
}

/// returns the first executable in PATH
/// will include mise bin paths or other paths added by mise
pub fn which_non_pristine<P: AsRef<Path>>(name: P) -> Option<PathBuf> {
    _which(name, &env::PATH_NON_PRISTINE)
}

/// Canonicalize a path and cache successful resolutions for the current process.
///
/// Use this for repeated comparisons against stable roots or PATH entries. Failed
/// canonicalizations are not cached because many callers handle paths that may be
/// created later in the same process.
///
/// A directory resolved earlier answers for the names below it too: see
/// [`resolve_below_cached_ancestor`].
pub fn canonicalize_cached(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return path.canonicalize().ok();
    }
    if let Some(path) = CANONICALIZE_CACHE.lock().unwrap().get(path).cloned() {
        return Some(path);
    }
    let steps = resolve_below_cached_ancestor(path);
    let canonicalized = match steps.last() {
        Some((_, resolved)) => resolved.clone(),
        None => path.canonicalize().ok()?,
    };
    let mut cache = CANONICALIZE_CACHE.lock().unwrap();
    // No component of a resolved path is a symlink, so each of its ancestors is
    // its own canonical form. Remembering them means a walk up from the cwd
    // (config discovery asks about every ancestor) resolves one path, not one
    // per level with a link lookup per component.
    for ancestor in canonicalized.ancestors().skip(1) {
        if cache.contains_key(ancestor) {
            break;
        }
        cache.insert(ancestor.to_path_buf(), ancestor.to_path_buf());
    }
    cache.extend(steps);
    cache.insert(path.to_path_buf(), canonicalized.clone());
    Some(canonicalized)
}

static CANONICALIZE_CACHE: Lazy<Mutex<HashMap<PathBuf, PathBuf>>> = Lazy::new(Default::default);

/// Resolves `path` from the nearest directory above it that [`canonicalize_cached`] has
/// resolved already, looking only at the names below that directory. Returns each of
/// those names as written with its resolution, `path` itself last, or nothing when the
/// system has to resolve the whole path.
///
/// The system resolves a path by reading every component as a link, the ones it has
/// resolved before included. The PATH entries of thirty installed tools share the eight
/// or so directories above the installs directory, and each entry read all of them
/// again.
///
/// Only names that are not links are resolved here, where the resolution is the
/// resolved parent with the name added. That holds on Linux alone: macOS and Windows
/// also correct the case of each name. A link, a name that is missing, a `..` (it can
/// step out of a link's target) and a spelling with `.`, a doubled or a trailing
/// separator (the last name then has to be a directory) are all left to the system.
#[cfg(target_os = "linux")]
fn resolve_below_cached_ancestor(path: &Path) -> Vec<(PathBuf, PathBuf)> {
    use std::path::Component;

    let plain = path
        .components()
        .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
        && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str();
    if !plain {
        return vec![];
    }
    let cached = {
        let cache = CANONICALIZE_CACHE.lock().unwrap();
        path.ancestors()
            .skip(1)
            .find_map(|ancestor| Some((ancestor, cache.get(ancestor)?.clone())))
    };
    let Some((ancestor, mut resolved)) = cached else {
        return vec![];
    };
    let Ok(below) = path.strip_prefix(ancestor) else {
        return vec![];
    };
    let mut written = ancestor.to_path_buf();
    let mut steps = vec![];
    for name in below {
        written.push(name);
        resolved.push(name);
        match resolved.symlink_metadata() {
            Ok(metadata) if !metadata.file_type().is_symlink() => {
                steps.push((written.clone(), resolved.clone()));
            }
            _ => return vec![],
        }
    }
    steps
}

#[cfg(not(target_os = "linux"))]
fn resolve_below_cached_ancestor(_path: &Path) -> Vec<(PathBuf, PathBuf)> {
    vec![]
}

/// Canonicalize a PATH entry for comparison against mise-managed directories.
///
/// Under WSL the default Windows PATH interop appends folders on the Windows drives,
/// at `/mnt/<drive>` unless `/etc/wsl.conf` moves them. Every path component there
/// costs a round trip to Windows, and resolving those folders added roughly half a
/// second to every `mise activate` and `hook-env`. So their literal path is returned
/// as the comparison key instead of resolving them. The literal path still matches a
/// mise directory that itself lives on a drive mount (e.g. an install root symlinked
/// to `/mnt/c`).
///
/// The cost is that a symlink on a drive mount to a mise-managed directory is not
/// recognized as one, and keeps its place on PATH. That is unsupported: PATH has to
/// name the managed directory itself. Telling such a link apart takes the very
/// lookups this avoids.
pub fn canonicalize_path_entry(path: &Path) -> Option<PathBuf> {
    if in_wsl() && is_on_windows_drive(path, &MOUNTS) {
        return Some(path.to_path_buf());
    }
    canonicalize_cached(path)
}

/// Like [`canonicalize_path_entry`], falling back to the original path.
pub fn canonicalize_path_entry_or_self(path: &Path) -> PathBuf {
    canonicalize_path_entry(path).unwrap_or_else(|| path.to_path_buf())
}

/// WSL sets the variables only in shells it opens itself. SSH shells and systemd
/// services lack them, so the filesystem is checked too.
fn in_wsl() -> bool {
    static WSL: Lazy<bool> = Lazy::new(|| {
        std::env::var_os("WSL_DISTRO_NAME").is_some()
            || std::env::var_os("WSL_INTEROP").is_some()
            || (cfg!(target_os = "linux") && crate::platform::is_wsl(Path::new("/")))
    });
    *WSL
}

/// `[automount] root` in `/etc/wsl.conf` moves the Windows drives, and the mount table
/// says where they are without asking Windows.
static MOUNTS: Lazy<Vec<Mount>> = Lazy::new(|| {
    fs::read("/proc/mounts")
        .map(|table| parse_mounts(&String::from_utf8_lossy(&table)))
        .unwrap_or_default()
});

#[derive(Debug, PartialEq)]
struct Mount {
    dir: PathBuf,
    /// Holds Windows folders: `9p` with `aname=drvfs` on WSL 2, and `drvfs` on WSL 1.
    windows: bool,
}

/// The mounts in a `/proc/mounts` table.
fn parse_mounts(table: &str) -> Vec<Mount> {
    table
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(' ').skip(1);
            let (dir, kind, options) = (fields.next()?, fields.next()?, fields.next()?);
            let windows = kind == "drvfs"
                || kind == "9p"
                    && options
                        .split([',', ';'])
                        .any(|option| option == "aname=drvfs");
            // The kernel escapes what would break the format. The backslash goes last, so
            // that one in a name does not start another escape.
            let dir = dir
                .replace("\\040", " ")
                .replace("\\011", "\t")
                .replace("\\012", "\n")
                .replace("\\134", "\\")
                .into();
            Some(Mount { dir, windows })
        })
        .collect()
}

/// True for a path on a Windows mount, or in `/mnt/<drive letter>`, where WSL mounts drives
/// by default. A Linux folder mounted inside a drive is not on Windows. Neither is a path
/// with `..` components, which could lead out of the mount and so still need resolving.
fn is_on_windows_drive(path: &Path, mounts: &[Mount]) -> bool {
    use std::path::Component;
    if path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    let depth = |dir: &Path| dir.components().count();
    // The innermost mount holds the path, and of several on one directory the last.
    let mount = mounts
        .iter()
        .filter(|mount| path.starts_with(&mount.dir))
        .max_by_key(|mount| depth(&mount.dir));
    if mount.is_some_and(|mount| mount.windows) {
        return true;
    }
    let on_default_mount = path.strip_prefix("/mnt").is_ok_and(|rest| {
        matches!(
            rest.components().next(),
            Some(Component::Normal(drive))
                if drive.len() == 1 && drive.as_encoded_bytes()[0].is_ascii_alphabetic()
        )
    });
    on_default_mount && mount.is_none_or(|mount| depth(&mount.dir) <= depth(Path::new("/mnt/c")))
}

/// Canonicalize a path using the process cache, falling back to the original
/// path when canonicalization fails.
pub fn canonicalize_or_self(path: &Path) -> PathBuf {
    canonicalize_cached(path).unwrap_or_else(|| path.to_path_buf())
}

/// How the shell scripts that mise writes as shims begin.
pub const GENERATED_SHELL_SHIM_HEADER: &str = "#!/bin/sh\n# mise generated shim\n";

/// Returns true if `path` is one of mise's shim directories.
///
/// The configured user and system shim directories qualify. An active shim outside these
/// configured directories is rejected per candidate instead of treating its
/// entire parent directory as shims, since that directory may also contain
/// legitimate executables.
///
/// Uses `paths_eq` + `replace_path` for the fast path (expands `~`,
/// case-insensitive on macOS/Windows), then falls back to `canonicalize_or_self`
/// so symlinked roots (e.g. `/usr/local/share` → `/private/usr/local/share` on
/// macOS) still match — the cached helper keeps this off the filesystem hot path.
pub fn is_mise_shims_dir(path: &Path) -> bool {
    ShimsDirs::current().contains(path)
}

/// mise's shim directories, looked up once to compare many paths against.
///
/// [`is_mise_shims_dir`] asks the settings where they are, and the filesystem whether each
/// exists, for every path it is given. Code that walks a whole `PATH` asks once here instead:
/// an exec builds several, and each entry of each cost two `lstat` calls.
pub struct ShimsDirs {
    literal: [PathBuf; 2],
    canonical: std::cell::OnceCell<Vec<PathBuf>>,
}

impl ShimsDirs {
    /// The directories as the settings name them now. Hold it for one pass over a list, not
    /// longer: a reshim can create a shims directory that did not exist.
    pub fn current() -> Self {
        Self {
            literal: [dirs::shims(), dirs::system_shims()],
            canonical: Default::default(),
        }
    }

    /// Whether `path` is one of the shim directories. See [`is_mise_shims_dir`].
    pub fn contains(&self, path: &Path) -> bool {
        let resolved = replace_path(path);
        if self.literal.iter().any(|shims| paths_eq(&resolved, shims)) {
            return true;
        }
        let canonical = self.canonical.get_or_init(|| {
            // A shims directory that does not exist has no other spelling, and the
            // comparison above already covered its own. Asking for its canonical form
            // would walk every parent only to fail, once for each `PATH` entry.
            self.literal
                .iter()
                .filter(|shims| shims.symlink_metadata().is_ok())
                .map(|shims| canonicalize_or_self(shims))
                .collect()
        });
        if canonical.is_empty() {
            return false;
        }
        let canon_input = canonicalize_path_entry_or_self(&resolved);
        canonical.iter().any(|shims| paths_eq(&canon_input, shims))
    }
}

/// Returns true if `path` resolves to the shim that delegated to this mise
/// process. Candidate-level filtering avoids excluding legitimate sibling
/// executables that happen to share a directory with the active shim.
pub fn is_active_mise_shim(path: &Path) -> bool {
    env::MISE_SHIM_PATH
        .read()
        .unwrap()
        .as_ref()
        .is_some_and(|active| paths_eq(&canonicalize_or_self(path), &canonicalize_or_self(active)))
}

/// Build a PATH value with mise shims filtered out, suitable for passing to
/// subprocesses via `.env("PATH", ...)`. Prevents infinite recursion when a
/// subprocess (e.g. `gh auth token`, `git credential fill`) resolves to a
/// mise shim that re-enters mise.
///
/// Uses the current process's PATH (`PATH_NON_PRISTINE`). For stripping
/// shims from an arbitrary PATH string (e.g. from `PRISTINE_ENV`), use
/// `strip_shims_from_path` instead.
pub fn path_env_without_shims() -> std::ffi::OsString {
    let filtered: Vec<_> = env::PATH_NON_PRISTINE
        .iter()
        .filter(|p| !is_mise_dispatch_dir(p))
        .cloned()
        .collect();
    std::env::join_paths(filtered)
        .unwrap_or_else(|_| std::env::var_os(&*env::PATH_KEY).unwrap_or_default())
}

/// Strip mise shims from an arbitrary PATH string. Use this when the
/// subprocess receives a custom env map (e.g. `PRISTINE_ENV`) rather
/// than inheriting the current process's PATH.
pub fn strip_shims_from_path(path_val: &str) -> String {
    strip_dispatch_dirs_in(path_val, None)
}

/// [`strip_shims_from_path`] for a subprocess known to run in `cwd`.
pub fn strip_shims_from_path_in(path_val: &str, cwd: &Path) -> String {
    strip_dispatch_dirs_in(path_val, Some(cwd))
}

fn strip_dispatch_dirs_in(path_val: &str, cwd: Option<&Path>) -> String {
    let filtered = env::split_paths(path_val).filter(|p| !is_dispatch_dir_from(p, cwd));
    std::env::join_paths(filtered)
        .unwrap_or_else(|_| std::ffi::OsString::from(path_val))
        .to_string_lossy()
        .into_owned()
}

/// Strip every mise dispatch directory (shims and command wrappers) from PATH.
/// This lets the command resolve a tool managed by mise or fall through to
/// rustup/the system without going through a shim or a wrapper.
pub fn strip_dispatch_dirs_from_path(path_val: &str) -> String {
    let filtered = env::split_paths(path_val).filter(|p| !is_mise_dispatch_dir(p));
    std::env::join_paths(filtered)
        .unwrap_or_else(|_| std::ffi::OsString::from(path_val))
        .to_string_lossy()
        .into_owned()
}

/// Strip mise's tool shim directories from PATH while keeping the command wrapper directory.
pub fn strip_shims_dir_from_path(path_val: &str) -> String {
    let filtered = env::split_paths(path_val).filter(|p| !is_mise_shims_dir(p));
    std::env::join_paths(filtered)
        .unwrap_or_else(|_| std::ffi::OsString::from(path_val))
        .to_string_lossy()
        .into_owned()
}

pub fn is_command_wrapper_dir(path: &Path) -> bool {
    let resolved = replace_path(path);
    paths_eq(&resolved, &dirs::COMMAND_WRAPPERS)
        || paths_eq(
            &canonicalize_path_entry_or_self(&resolved),
            &canonicalize_or_self(&dirs::COMMAND_WRAPPERS),
        )
}

/// Returns true if a command found in `path` would re-enter mise: a shim directory or the
/// command wrapper directory. Use it to build the `PATH` of a subprocess.
///
/// This includes the shim directory of another data directory. Overriding `MISE_DATA_DIR`
/// moves the configured shim directory, but the one already on `PATH` stays there, and its
/// shims would start this mise again, each from a new child process.
pub fn is_mise_dispatch_dir(path: &Path) -> bool {
    is_dispatch_dir_from(path, None)
}

/// [`is_mise_dispatch_dir`] for a command that this process looks up itself, which searches a
/// relative `PATH` entry from its own directory.
pub fn is_mise_dispatch_dir_here(path: &Path) -> bool {
    is_dispatch_dir_from(path, Some(Path::new(".")))
}

/// [`is_mise_dispatch_dir`] for a subprocess that runs in `cwd`, where that is known. A relative
/// `PATH` entry is looked up from the subprocess's directory, so without it there is nothing to
/// judge such an entry by.
fn is_dispatch_dir_from(path: &Path, cwd: Option<&Path>) -> bool {
    is_mise_shims_dir(path) || is_command_wrapper_dir(path) || is_other_shims_dir(path, cwd)
}

/// Whether `path` is a mise shim directory that the settings do not name, judged by what it
/// holds. Only a directory called `shims` is looked into: mise's shims can also be in a shared
/// directory such as `~/.local/bin`, which must not be removed from `PATH` as a whole.
///
/// Other version managers have large `shims` directories, so each is read once per process.
fn is_other_shims_dir(path: &Path, cwd: Option<&Path>) -> bool {
    static CACHE: Lazy<Mutex<HashMap<PathBuf, bool>>> = Lazy::new(Default::default);
    let path = replace_path(path);
    // `paths_eq` ignores case where the filesystem does by default.
    let named_shims = |name| paths_eq(Path::new(name), Path::new("shims"));
    if !path.file_name().is_some_and(named_shims) {
        return false;
    }
    let path = match cwd {
        Some(cwd) => cwd.join(&path),
        None => path,
    };
    // Joining a relative `cwd` leaves it relative to this process's directory.
    if cwd.is_none() && path.is_relative() {
        return false;
    }
    let Ok(path) = std::path::absolute(path) else {
        return false;
    };
    if let Some(&holds_shims) = CACHE.lock().unwrap().get(&path) {
        return holds_shims;
    }
    let holds_shims = holds_mise_shims(&path);
    CACHE.lock().unwrap().insert(path, holds_shims);
    holds_shims
}

fn holds_mise_shims(dir: &Path) -> bool {
    // Windows shims are copies or scripts rather than symlinks, so go by the marker that
    // mise writes beside them.
    if cfg!(windows) {
        return dir.join(".mode").is_file();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mise_bin = canonicalize_or_self(&env::MISE_BIN);
    // Shims share a target, so each target is resolved once.
    let mut other_targets = HashSet::new();
    entries.flatten().any(|entry| {
        let shim = entry.path();
        match fs::read_link(&shim) {
            // A shim of another mise install, or one whose mise is gone, is still named so.
            Ok(target) if target.file_name().is_some_and(|name| name == "mise") => true,
            Ok(target) => other_targets.insert(target) && canonicalize_or_self(&shim) == mise_bin,
            // Plugin shims are scripts.
            Err(_) => entry.file_type().is_ok_and(|kind| kind.is_file()) && is_shim_script(&shim),
        }
    })
}

fn is_shim_script(path: &Path) -> bool {
    // Plenty for a shim, and a bound on what is read from another tool's shims.
    let mut contents = Vec::new();
    File::open(path)
        .and_then(|file| file.take(4096).read_to_end(&mut contents))
        .is_ok_and(|_| is_generated_shell_shim(&contents))
}

/// Whether `contents` is a shell script that mise, now or before its shims had a header, wrote
/// as a shim.
pub fn is_generated_shell_shim(contents: &[u8]) -> bool {
    contents.starts_with(GENERATED_SHELL_SHIM_HEADER.as_bytes()) || is_legacy_plugin_shim(contents)
}

fn is_legacy_plugin_shim(contents: &[u8]) -> bool {
    let Ok(contents) = std::str::from_utf8(contents) else {
        return false;
    };
    let mut lines = contents.lines();
    lines.next() == Some("#!/bin/sh")
        && lines
            .next()
            .is_some_and(|line| line.starts_with("export ASDF_DATA_DIR=") && line.len() > 21)
        && lines
            .next()
            .is_some_and(|line| line.starts_with("export PATH=\"") && line.ends_with(":$PATH\""))
        && lines
            .next()
            .is_some_and(|line| line.starts_with("mise x -- ") && line.ends_with(" \"$@\""))
        && lines.next().is_none()
}

/// returns the first executable in PATH, excluding the mise shim directories
/// use this for internal tool lookups to avoid recursive shim invocations
/// (shims call `mise exec`, which would re-enter the same code path)
pub fn which_no_shims<P: AsRef<Path>>(name: P) -> Option<PathBuf> {
    which_all_no_shims(name).next()
}

/// [`which_no_shims`] for every match, in `PATH` order, for a caller that may
/// have to pass one over.
pub fn which_all_no_shims<P: AsRef<Path>>(name: P) -> impl Iterator<Item = PathBuf> {
    let name = name.as_ref().to_path_buf();
    // Telling whether a directory is one of mise's resolves it, so that is asked only of a
    // directory that holds the command, not of every `PATH` entry.
    env::PATH_NON_PRISTINE.iter().filter_map(move |path| {
        let bin = path.join(&name);
        (is_executable(&bin) && !is_mise_dispatch_dir_here(path)).then_some(bin)
    })
}

fn _which<P: AsRef<Path>>(name: P, paths: &[PathBuf]) -> Option<PathBuf> {
    let name = name.as_ref();
    paths.iter().find_map(|path| {
        let bin = path.join(name);
        if is_executable(&bin) { Some(bin) } else { None }
    })
}

#[cfg(not(windows))]
pub fn executable_names(bin: &str) -> Vec<String> {
    vec![bin.to_string()]
}

#[cfg(windows)]
pub fn executable_names(bin: &str) -> Vec<String> {
    let mut names = vec![bin.to_string()];
    if Path::new(bin).extension().is_none() {
        for ext in &Settings::get().windows_executable_extensions {
            let name = if ext.is_empty() {
                bin.to_string()
            } else {
                format!("{bin}.{ext}")
            };
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

/// Unpacking may always produce this much, whatever `extract_max_ratio` allows:
/// a small download that compresses well is no threat to the disk. Lower in
/// tests, which have to unpack more than this to reach the limit.
const EXTRACT_MIN_LIMIT: u64 = if cfg!(test) {
    256 * 1024
} else {
    256 * 1024 * 1024
};

/// The most bytes unpacking `input` may produce: `extract_max_ratio` times its
/// size, and at least `EXTRACT_MIN_LIMIT`. Release archives rarely unpack to
/// more than 10 times their size, while 1 GiB of zeroes is under 1 KiB of
/// bzip2, so without a bound a small download could fill the disk.
pub fn extract_limit(input: &Path) -> Result<u64> {
    Ok(extract_limit_for_size(input.metadata()?.len()))
}

/// [`extract_limit`] for `size` bytes of input.
pub(crate) fn extract_limit_for_size(size: u64) -> u64 {
    let ratio = Settings::get().extract_max_ratio;
    if ratio <= 0 {
        return u64::MAX;
    }
    size.saturating_mul(ratio as u64).max(EXTRACT_MIN_LIMIT)
}

/// One [`extract_limit`] for all the archives of an install whose number its
/// input chooses, such as one per binary a crate names. Each archive is
/// already held to its own limit while it is unpacked; the budget holds them
/// together to the limit of a single archive of their combined size.
#[derive(Debug, Default)]
pub struct ExtractBudget {
    archives: u64,
    unpacked: u64,
}

impl ExtractBudget {
    /// Counts `archive` and the tree it was just unpacked to, and fails once
    /// the archives counted so far have unpacked to more than their limit.
    pub fn add(&mut self, archive: &Path, unpacked: &Path) -> Result<()> {
        self.archives = self.archives.saturating_add(archive.metadata()?.len());
        for entry in WalkDir::new(unpacked) {
            let entry = entry?;
            if entry.file_type().is_file() {
                self.unpacked = self.unpacked.saturating_add(entry.metadata()?.len());
            }
        }
        let limit = extract_limit_for_size(self.archives);
        if self.unpacked > limit {
            return Err(extract_limit_error(limit).into());
        }
        Ok(())
    }
}

pub fn extract_limit_error(limit: u64) -> std::io::Error {
    std::io::Error::other(format!(
        "unpacked size exceeds {limit} bytes, the limit set by the extract_max_ratio setting"
    ))
}

/// One [`extract_limit`] for code that decodes archives itself instead of
/// unpacking them through this module: everything read through
/// [`Self::reader`] counts against it. Archives whose number their source
/// chooses, such as the layers of an image or the packages of a conda
/// environment, share the limit of a single archive of their combined size,
/// like the archives of an [`ExtractBudget`].
#[derive(Debug, Clone)]
pub struct ExtractLimit {
    limit: u64,
    remaining: u64,
}

impl ExtractLimit {
    /// The limit for the archives at `inputs` together.
    pub fn for_inputs<P: AsRef<Path>>(inputs: impl IntoIterator<Item = P>) -> Result<Self> {
        let mut size = 0u64;
        for input in inputs {
            size = size.saturating_add(input.as_ref().metadata()?.len());
        }
        Ok(Self::of(extract_limit_for_size(size)))
    }

    /// A limit of `limit` bytes, whatever the setting and the size of the
    /// archives.
    pub fn of(limit: u64) -> Self {
        Self {
            limit,
            remaining: limit,
        }
    }

    /// `decoder`, failing once it and the readers before it have produced
    /// more than the limit.
    pub fn reader<R: Read>(&mut self, decoder: R) -> ExtractLimitReader<'_, R> {
        ExtractLimitReader {
            inner: decoder,
            limit: self,
        }
    }

    /// Counts `bytes` that are about to be written, and fails if that takes
    /// what was counted so far over the limit.
    pub fn take(&mut self, bytes: u64) -> std::io::Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or_else(|| extract_limit_error(self.limit))?;
        Ok(())
    }
}

/// See [`ExtractLimit::reader`].
#[derive(Debug)]
pub struct ExtractLimitReader<'a, R> {
    inner: R,
    limit: &'a mut ExtractLimit,
}

impl<R: Read> Read for ExtractLimitReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.limit.take(n as u64)?;
        Ok(n)
    }
}

/// Fails once more than `remaining` bytes have been read from `inner`.
struct LimitedReader<R> {
    inner: R,
    limit: u64,
    remaining: u64,
}

impl<R: Read> LimitedReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            limit,
            remaining: limit,
        }
    }

    /// Bounds what `decoder` may produce from the compressed file `input`.
    fn for_input(input: &Path, decoder: R) -> Result<Self> {
        Ok(Self::new(decoder, extract_limit(input)?))
    }
}

impl<R: Read> Read for LimitedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.remaining = self
            .remaining
            .checked_sub(n as u64)
            .ok_or_else(|| extract_limit_error(self.limit))?;
        Ok(n)
    }
}

pub fn un_gz(input: &Path, dest: &Path) -> Result<()> {
    debug!("gunzip {} > {}", input.display(), dest.display());
    let f = File::open(input)?;
    let mut dec = LimitedReader::for_input(input, GzDecoder::new(f))?;
    let mut output = File::create(dest)?;
    std::io::copy(&mut dec, &mut output)
        .wrap_err_with(|| format!("failed to un-gzip: {}", display_path(input)))?;
    Ok(())
}

pub fn un_xz(input: &Path, dest: &Path) -> Result<()> {
    debug!("xz -d {} -c > {}", input.display(), dest.display());
    let f = File::open(input)?;
    let mut dec = LimitedReader::for_input(input, xz2::read::XzDecoder::new(f))?;
    let mut output = File::create(dest)?;
    std::io::copy(&mut dec, &mut output)
        .wrap_err_with(|| format!("failed to un-xz: {}", display_path(input)))?;
    Ok(())
}

/// The largest zstd window mise decodes: 2^30 (1 GiB). libzstd refuses frames
/// with a window above 2^27 (128 MiB) unless the caller raises the limit, the
/// same limit the `zstd` CLI lifts with `--long`. Large release archives such
/// as LLVM's are compressed with a 1 GiB window. Going no higher bounds the
/// memory an archive can make the decoder allocate, and 2^30 is also the most
/// libzstd supports on 32-bit platforms.
const ZSTD_WINDOW_LOG_MAX: u32 = 30;

fn zstd_decoder<R: Read>(reader: R) -> Result<zstd::Decoder<'static, BufReader<R>>> {
    let mut dec = zstd::Decoder::new(reader)?;
    dec.window_log_max(ZSTD_WINDOW_LOG_MAX)?;
    Ok(dec)
}

pub fn un_zst(input: &Path, dest: &Path) -> Result<()> {
    debug!("zstd -d {} -c > {}", input.display(), dest.display());
    let f = File::open(input)?;
    let mut dec = LimitedReader::for_input(input, zstd_decoder(f)?)?;
    let mut output = File::create(dest)?;
    std::io::copy(&mut dec, &mut output)
        .wrap_err_with(|| format!("failed to un-zst: {}", display_path(input)))?;
    Ok(())
}

pub fn un_bz2(input: &Path, dest: &Path) -> Result<()> {
    debug!("bzip2 -d {} -c > {}", input.display(), dest.display());
    let f = File::open(input)?;
    let mut dec = LimitedReader::for_input(input, BzDecoder::new(f))?;
    let mut output = File::create(dest)?;
    std::io::copy(&mut dec, &mut output)
        .wrap_err_with(|| format!("failed to un-bz2: {}", display_path(input)))?;
    Ok(())
}

/// Run long blocking work (archive extraction, subprocess waits) without tying up a tokio worker.
///
/// Extraction can take seconds and is called directly from async install paths, where it would
/// otherwise block a runtime worker thread for the duration. On mise's multi-threaded runtime
/// (see `main.rs`), `tokio::task::block_in_place` hands the worker's core off to another thread so
/// concurrent tasks (progress bars, downloads, other installs) keep running. Outside a runtime, or
/// on a current-thread runtime (e.g. `#[tokio::test]`), `block_in_place` would panic, so fall back
/// to running the closure inline.
pub fn run_blocking<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

pub fn decompress_file(input: &Path, dest: &Path, format: ExtractionFormat) -> Result<()> {
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        create_dir_all(parent)?;
    }

    run_blocking(|| match format {
        ExtractionFormat::Gz => un_gz(input, dest),
        ExtractionFormat::Xz => un_xz(input, dest),
        ExtractionFormat::Zst => un_zst(input, dest),
        ExtractionFormat::Bz2 => un_bz2(input, dest),
        ExtractionFormat::Br | ExtractionFormat::Lz4 | ExtractionFormat::Sz => {
            bail!("{format} format not supported")
        }
        _ => bail!("unsupported compressed file format: {}", format),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, strum::EnumString, strum::Display)]
pub enum ExtractionFormat {
    #[strum(to_string = "tar.gz", serialize = "tgz")]
    TarGz,
    #[strum(serialize = "gz")]
    Gz,
    #[strum(to_string = "tar.xz", serialize = "txz")]
    TarXz,
    #[strum(serialize = "xz")]
    Xz,
    #[strum(to_string = "tar.bz2", serialize = "tbz2", serialize = "tbz")]
    TarBz2,
    #[strum(serialize = "bz2")]
    Bz2,
    #[strum(to_string = "tar.zst", serialize = "tzst")]
    TarZst,
    #[strum(serialize = "zst")]
    Zst,
    #[strum(serialize = "tar")]
    Tar,
    #[strum(to_string = "zip", serialize = "vsix")]
    Zip,
    #[strum(serialize = "7z")]
    SevenZip,
    #[strum(to_string = "tar.br", serialize = "tbr")]
    TarBr,
    #[strum(serialize = "br")]
    Br,
    #[strum(to_string = "tar.lz4", serialize = "tlz4")]
    TarLz4,
    #[strum(serialize = "lz4")]
    Lz4,
    #[strum(to_string = "tar.sz", serialize = "tsz")]
    TarSz,
    #[strum(serialize = "sz")]
    Sz,
    #[strum(serialize = "rar")]
    Rar,
    /// A Windows Installer package, unpacked as `msiexec /a` lays it out.
    #[strum(serialize = "msi")]
    Msi,
    /// A macOS disk image, unpacked as what the mounted volume holds.
    #[strum(serialize = "dmg")]
    Dmg,
    /// A macOS installer package, expanded without installing it.
    #[strum(serialize = "pkg")]
    Pkg,
    #[strum(serialize = "raw")]
    Raw,
}

impl ExtractionFormat {
    pub fn from_file_name(filename: &str) -> Self {
        let filename = filename.to_lowercase();

        if let Some(idx) = filename.rfind(".tar.") {
            let ext = &filename[idx + 1..];
            if let Some(fmt) = Self::from_ext(ext) {
                return fmt;
            }
        }

        if let Some(ext) = Path::new(&filename).extension().and_then(|s| s.to_str()) {
            Self::from_ext(ext).unwrap_or(ExtractionFormat::Raw)
        } else {
            ExtractionFormat::Raw
        }
    }

    pub fn from_ext(ext: &str) -> Option<Self> {
        ext.to_lowercase().parse().ok()
    }

    /// The format a download's name implies, falling back to its leading
    /// bytes when the name carries no known extension — as brew does, since
    /// URLs such as `codeload.github.com/<owner>/<repo>/tar.gz/refs/tags/<tag>`
    /// end without one.
    pub fn detect(path: &Path, filename: &str) -> Result<Self> {
        match Self::from_file_name(filename) {
            ExtractionFormat::Raw => Ok(Self::from_magic(path)?.unwrap_or(ExtractionFormat::Raw)),
            format => Ok(format),
        }
    }

    /// Identify an archive by its content. A compressed stream only counts as
    /// a tarball when its payload opens with a ustar header, so a bare
    /// compressed file or a binary is never mistaken for an archive.
    pub fn from_magic(path: &Path) -> Result<Option<Self>> {
        let mut magic = [0; 6];
        let len = File::open(path)?.read(&mut magic)?;
        let magic = &magic[..len];
        if magic.starts_with(b"PK\x03\x04") {
            return Ok(Some(ExtractionFormat::Zip));
        }
        let format = if magic.starts_with(&[0x1f, 0x8b]) {
            ExtractionFormat::TarGz
        } else if magic.starts_with(b"\xfd7zXZ\0") {
            ExtractionFormat::TarXz
        } else if magic.starts_with(b"BZh") {
            ExtractionFormat::TarBz2
        } else if magic.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
            ExtractionFormat::TarZst
        } else {
            ExtractionFormat::Tar
        };
        let mut header = Vec::with_capacity(512);
        // a stream that fails to decode is not an archive we can unpack
        let decoded = open_tar(format, path)?.take(512).read_to_end(&mut header);
        let is_tar = decoded.is_ok() && header.get(257..262) == Some(&b"ustar"[..]);
        Ok(is_tar.then_some(format))
    }

    pub fn is_archive(&self) -> bool {
        self.is_tar_archive()
            || matches!(
                self,
                ExtractionFormat::Zip
                    | ExtractionFormat::SevenZip
                    | ExtractionFormat::Rar
                    | ExtractionFormat::Msi
            )
            || self.is_macos_package()
    }

    /// A format only macOS's own tools can unpack.
    pub fn is_macos_package(&self) -> bool {
        matches!(self, ExtractionFormat::Dmg | ExtractionFormat::Pkg)
    }

    pub fn is_tar_archive(&self) -> bool {
        matches!(
            self,
            ExtractionFormat::TarGz
                | ExtractionFormat::TarXz
                | ExtractionFormat::TarBz2
                | ExtractionFormat::TarZst
                | ExtractionFormat::Tar
                | ExtractionFormat::TarBr
                | ExtractionFormat::TarLz4
                | ExtractionFormat::TarSz
        )
    }

    pub fn is_compressed_file(&self) -> bool {
        matches!(
            self,
            ExtractionFormat::Gz
                | ExtractionFormat::Xz
                | ExtractionFormat::Bz2
                | ExtractionFormat::Zst
                | ExtractionFormat::Br
                | ExtractionFormat::Lz4
                | ExtractionFormat::Sz
        )
    }

    pub fn extension(&self) -> Option<String> {
        (*self != ExtractionFormat::Raw).then(|| self.to_string())
    }
}

pub struct ExtractOptions<'a> {
    pub strip_components: usize,
    pub pr: Option<&'a dyn SingleReport>,
    /// When false, files will be extracted with current timestamp instead of archive's mtime
    pub preserve_mtime: bool,
}

impl<'a> Default for ExtractOptions<'a> {
    fn default() -> Self {
        Self {
            strip_components: 0,
            pr: None,
            preserve_mtime: true,
        }
    }
}

pub fn extract_archive(
    archive: &Path,
    dest: &Path,
    format: ExtractionFormat,
    opts: &ExtractOptions,
) -> Result<()> {
    match format {
        ExtractionFormat::TarGz
        | ExtractionFormat::TarXz
        | ExtractionFormat::TarBz2
        | ExtractionFormat::TarZst
        | ExtractionFormat::Tar
        | ExtractionFormat::TarBr
        | ExtractionFormat::TarLz4
        | ExtractionFormat::TarSz
        | ExtractionFormat::Raw => untar(archive, dest, format, opts),
        ExtractionFormat::Zip => unzip(archive, dest, opts),
        ExtractionFormat::SevenZip => un7z(archive, dest, opts),
        ExtractionFormat::Msi => msi_package::unmsi(archive, dest, opts),
        ExtractionFormat::Dmg | ExtractionFormat::Pkg => {
            unpack_macos_package(archive, dest, format, opts)
        }
        ExtractionFormat::Gz
        | ExtractionFormat::Xz
        | ExtractionFormat::Bz2
        | ExtractionFormat::Zst
        | ExtractionFormat::Br
        | ExtractionFormat::Lz4
        | ExtractionFormat::Sz => {
            bail!("extract_archive does not support compressed single-file format: {format}")
        }
        ExtractionFormat::Rar => bail!("rar format not supported"),
    }
}

/// Unpacks a `.dmg` or `.pkg` into `dest`, which may already hold files.
fn unpack_macos_package(
    archive: &Path,
    dest: &Path,
    format: ExtractionFormat,
    opts: &ExtractOptions,
) -> Result<()> {
    if opts.strip_components > 0 {
        bail!("strip_components is not supported for .{format} files");
    }
    if !cfg!(target_os = "macos") {
        bail!("a .{format} file can only be unpacked on macOS");
    }
    if let Some(pr) = opts.pr {
        pr.set_message(format!(
            "extract {}",
            archive.file_name().unwrap_or_default().to_string_lossy()
        ));
    }
    if format == ExtractionFormat::Dmg {
        create_dir_all(dest)?;
        un_dmg_detaching_with(
            archive,
            dest,
            opts.pr,
            diskutil_replaces_hdiutil_detach(),
            true,
        )?;
    } else {
        unpack_pkg(archive, dest)?;
    }
    if !opts.preserve_mtime {
        reset_dir_mtime_to_now(dest)?;
    }
    Ok(())
}

/// Expands the `.pkg` at `archive` into `dest`, which may already hold files.
fn unpack_pkg(archive: &Path, dest: &Path) -> Result<()> {
    // `pkgutil` creates its destination and refuses one that exists.
    if dest.exists() && fs::read_dir(dest)?.next().is_none() {
        fs::remove_dir(dest)?;
    }
    if !dest.exists() {
        return un_pkg_within_limit(archive, dest);
    }
    let tmp = tempfile::TempDir::new_in(dest.parent().unwrap_or(dest))?;
    let expanded = tmp.path().join("pkg");
    un_pkg_within_limit(archive, &expanded)?;
    copy_dir_all_preserve_symlinks_skipping(&expanded, dest, &[], true, None, true)
}

/// [`un_pkg`], stopped once `dest` outgrows what `archive` may unpack to.
/// `pkgutil` writes the files itself, so they are measured while it runs, and it
/// may get somewhat past the limit before it is stopped.
fn un_pkg_within_limit(archive: &Path, dest: &Path) -> Result<()> {
    let limit = extract_limit(archive)?;
    debug!(
        "pkgutil --expand-full {} {}",
        archive.display(),
        dest.display()
    );
    run_blocking(|| -> Result<()> {
        let pkgutil = cmd!("pkgutil", "--expand-full", archive, dest).start()?;
        while pkgutil.try_wait()?.is_none() {
            let started = std::time::Instant::now();
            // Files come and go under the walk, so what cannot be read is
            // left for the check of the finished tree.
            if regular_file_bytes(WalkDir::new(dest).into_iter()) > limit {
                pkgutil.kill()?;
                // Nothing may still be writing when the caller cleans up. The
                // wait reports the kill as a failure, which the limit explains.
                let _ = pkgutil.wait();
                return Err(extract_limit_error(limit).into());
            }
            // A big tree takes a while to walk: do not spend the time on that.
            let pause = (started.elapsed() * 4).max(Duration::from_millis(50));
            std::thread::sleep(pause);
        }
        Ok(())
    })?;
    ensure_tree_within_extract_limit(archive, dest, &[])
}

/// Fails when the files of `tree`, apart from the entries at its root named in
/// `skip`, take more than `archive` may unpack to. For the formats that mise
/// cannot meter while they are written.
fn ensure_tree_within_extract_limit(archive: &Path, tree: &Path, skip: &[&str]) -> Result<()> {
    let mut limit = ExtractLimit::for_inputs([archive])?;
    let entries = WalkDir::new(tree).into_iter().filter_entry(|entry| {
        entry.depth() != 1
            || !entry
                .file_name()
                .to_str()
                .is_some_and(|name| skip.contains(&name))
    });
    for entry in entries {
        let entry = entry?;
        if entry.file_type().is_file() {
            limit.take(entry.metadata()?.len())?;
        }
    }
    Ok(())
}

pub fn untar(
    archive: &Path,
    dest: &Path,
    format: ExtractionFormat,
    opts: &ExtractOptions,
) -> Result<()> {
    if !format.is_tar_archive() && format != ExtractionFormat::Raw {
        bail!("untar only supports tar formats, got {}", format);
    }

    debug!("tar -xf {} -C {}", archive.display(), dest.display());
    if let Some(pr) = &opts.pr {
        pr.set_message(format!(
            "extract {}",
            archive.file_name().unwrap().to_string_lossy()
        ));
    }

    let err = || {
        let archive = display_path(archive);
        let dest = display_path(dest);
        format!("failed to extract tar: {archive} to {dest}")
    };

    run_blocking(|| {
        let tar = open_tar(format, archive)?;
        create_dir_all(dest).wrap_err_with(err)?;
        let copy_limit = extract_limit(archive)?;
        // AppleDouble sidecars are dealt with in there, before stripping, which unwraps a
        // top-level directory away from its `._<dir>` sidecar.
        unpack_tar(tar, dest, opts.preserve_mtime, true, copy_limit).wrap_err_with(err)?;
        strip_archive_path_components(dest, opts.strip_components).wrap_err_with(|| {
            format!(
                "failed to strip path components from tar archive: {}",
                display_path(archive)
            )
        })
    })
}

/// Unpacks the tar stream `tar` into `dest` one entry at a time, so that a failure names the
/// entry, and so that a hard link the filesystem refuses can be written as a copy of its
/// target, as Android requires of unprivileged apps such as Termux. A symlink Windows refuses
/// to make without privileges becomes a copy of the file it names, too
/// (`copy_unavailable_symlinks`). AppleDouble sidecars are
/// folded in or removed (`merge_appledouble_files`). Returns whether the archive holds one.
///
/// Without `try_hard_links`, every hard link is written as a copy, which lets tests run that
/// fallback on a filesystem that allows links.
///
/// `copy_limit` bounds the bytes written by such copies, which the archive stream does not
/// carry and its own limit therefore does not count.
fn unpack_tar<R: Read>(
    tar: R,
    dest: &Path,
    preserve_mtime: bool,
    try_hard_links: bool,
    copy_limit: u64,
) -> Result<bool> {
    let mut unpack_opts = UnpackOptions::default();
    unpack_opts.preserve_mtime = preserve_mtime;
    let mut archive = Archive::new(tar);
    let mut unpacker = jdx_tar::EntryUnpacker::new(dest, &mut unpack_opts)?;
    let root = fs::canonicalize(dest)?;
    let mut saw_appledouble = false;
    let mut copied = 0u64;
    let mut unavailable_symlinks = UnavailableSymlinks::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        trace!("extracting {}", path.display());
        if is_appledouble_name(&path) {
            saw_appledouble = true;
        }
        forget_replaced_symlinks(&mut unavailable_symlinks, &path);
        if entry.entry_type() != EntryType::Hardlink {
            let summary = unpacker
                .unpack(&mut entry)
                .wrap_err_with(|| format!("extract {}", path.display()))?;
            if summary
                .skipped
                .iter()
                .any(|skipped| matches!(skipped.reason, SkipReason::SymlinkUnavailable))
            {
                let target = entry.header().link_name().map(|t| t.into_owned());
                if let (Some(target), Some(key)) = (target, windows_name_key(&path)) {
                    unavailable_symlinks.insert(key, (path, target));
                }
            }
            continue;
        }
        let target = entry
            .header()
            .link_name()
            .map(|t| t.into_owned())
            .unwrap_or_default();
        let link_err = if try_hard_links {
            match unpacker.unpack(&mut entry) {
                Ok(_) => continue,
                Err(e) if hard_link_refused(&e) => e,
                Err(e) => {
                    return Err(e).wrap_err_with(|| {
                        format!("hard link {} -> {}", path.display(), target.display())
                    });
                }
            }
        } else {
            std::io::Error::from(std::io::ErrorKind::Unsupported)
        };
        debug!(
            "hard link {} -> {} failed ({link_err}), copying it instead",
            path.display(),
            target.display()
        );
        copied = copied.saturating_add(
            copy_hard_link_target(&root, &path, &target, copy_limit.saturating_sub(copied))
                .wrap_err_with(|| {
                    format!(
                        "hard link {} -> {}: {link_err}, and copying the target instead failed",
                        path.display(),
                        target.display()
                    )
                })?,
        );
    }
    // After every entry, since a link may name a file later in the archive.
    copy_unavailable_symlinks(
        &root,
        &unavailable_symlinks,
        copy_limit.saturating_sub(copied),
    )?;
    // While every directory is still writable: finishing gives directories their archived
    // modes, and a sidecar in a read-only one could no longer be removed.
    if saw_appledouble {
        merge_appledouble_files(dest)?;
    }
    unpacker.finish()?;
    Ok(saw_appledouble)
}

/// Symlinks Windows refused to make without privileges, by the name Windows gives their path
/// ([`windows_name_key`]), each with its archive path and link target. A later entry at the
/// same path drops its link, as it would replace a link made.
type UnavailableSymlinks = HashMap<String, (PathBuf, PathBuf)>;

/// Drops the queued links a later entry at `path` replaces, as it would replace links made:
/// one at `path`, and one at a directory above it, which the entry makes a directory.
fn forget_replaced_symlinks(links: &mut UnavailableSymlinks, path: &Path) {
    if links.is_empty() {
        return;
    }
    let Ok(relative) = archive_relative_path(path) else {
        return;
    };
    for replaced in relative.ancestors() {
        if let Some(key) = windows_name_key(replaced) {
            links.remove(&key);
        }
    }
}

/// The archive path `path` as Windows compares names, ignoring case, so that two spellings
/// of one file are one key. `None` for a path that escapes the archive.
fn windows_name_key(path: &Path) -> Option<String> {
    let relative = archive_relative_path(path).ok()?;
    Some(
        relative
            .to_string_lossy()
            .chars()
            .map(simple_uppercase)
            .collect(),
    )
}

/// `c` in upper case when that is one character, as NTFS compares names: by a table that
/// maps each character to one, so `ς` and `σ` are both `Σ` while `ß` stays `ß`.
fn simple_uppercase(c: char) -> char {
    let mut upper = c.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(upper), None) => upper,
        _ => c,
    }
}

/// Writes, for each symlink in `links`, a copy of the file it links to, when that is a regular
/// file inside the archive. The install then holds the file the program behind the link would
/// run, and the files `mise lock` counts for it on any host, where such a link counts as a
/// copy of its target (`crate::install_tree` in mise). A link to another such link is copied
/// from the file that one names, whatever their order in the archive and whatever file was at
/// its path before. A link to a directory, to nothing, out of the archive or round in a circle
/// stays missing, as before; mise records no Windows digest for one. A copy that fails, or
/// would take the copies past `limit` bytes in all, fails the extraction, as a refused hard
/// link's copy does.
fn copy_unavailable_symlinks(root: &Path, links: &UnavailableSymlinks, limit: u64) -> Result<()> {
    let mut sources = HashMap::new();
    let mut copied = 0u64;
    let mut keys: Vec<&String> = links.keys().collect();
    keys.sort();
    for key in keys {
        let (path, target) = &links[key];
        let source = link_source(links, key, &mut sources).filter(|source| {
            check_archive_parents(root, source, false).is_ok()
                && fs::symlink_metadata(root.join(source)).is_ok_and(|meta| meta.is_file())
        });
        let Some(source) = source else {
            debug!(
                "symlink {} -> {} is unavailable and names no file in the archive to copy",
                path.display(),
                target.display()
            );
            continue;
        };
        let n = copy_hard_link_target(root, path, &source, limit.saturating_sub(copied))
            .wrap_err_with(|| {
                format!(
                    "symlink {} -> {}: Windows does not allow it here, and copying the file it names instead failed",
                    path.display(),
                    target.display()
                )
            })?;
        copied = copied.saturating_add(n);
    }
    Ok(())
}

/// The archive path of the file the queued link at `key` stands for: its target, or, when
/// that is another queued link, the file that one stands for. `None` for a target out of the
/// archive or a circle of links. `sources` keeps each link's answer, so a chain is followed
/// once however many links share it.
fn link_source(
    links: &UnavailableSymlinks,
    key: &str,
    sources: &mut HashMap<String, Option<PathBuf>>,
) -> Option<PathBuf> {
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut current = key.to_string();
    let source = loop {
        if let Some(known) = sources.get(&current) {
            break known.clone();
        }
        if !seen.insert(current.clone()) {
            break None;
        }
        let (path, target) = &links[&current];
        chain.push(current.clone());
        let Some(next) = path
            .parent()
            .and_then(|parent| resolve_in_archive(parent, target))
        else {
            break None;
        };
        match windows_name_key(&next) {
            Some(next_key) if links.contains_key(&next_key) => current = next_key,
            _ => break Some(next),
        }
    };
    for link in chain {
        sources.insert(link, source.clone());
    }
    source
}

/// The archive path a symlink in the archive directory `dir` names by `target`, resolving `.`
/// and `..` by their names. `None` for an absolute target or one that climbs out of the
/// archive.
fn resolve_in_archive(dir: &Path, target: &Path) -> Option<PathBuf> {
    let mut resolved = PathBuf::new();
    for component in dir.components().chain(target.components()) {
        match component {
            std::path::Component::Normal(part) => resolved.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !resolved.pop() {
                    return None;
                }
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => return None,
        }
    }
    Some(resolved)
}

/// Whether `err`, from making a hard link, says the filesystem or the platform does not allow
/// one here, so that a copy of the target can stand in for it.
fn hard_link_refused(err: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(
        err.kind(),
        // EPERM and EACCES: Android denies link(2) to unprivileged apps.
        ErrorKind::PermissionDenied
            // EXDEV, EMLINK, ENOTSUP/EOPNOTSUPP: filesystems without (enough) hard links.
            | ErrorKind::CrossesDevices
            | ErrorKind::TooManyLinks
            | ErrorKind::Unsupported
    )
}

/// The components of the archive path `path`, refusing an absolute path or `..`, which could
/// name a file outside the extraction root.
fn archive_relative_path(path: &Path) -> std::io::Result<PathBuf> {
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(part) => relative.push(part),
            std::path::Component::CurDir => {}
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("archive path escapes the destination: {}", path.display()),
                ));
            }
        }
    }
    if relative.as_os_str().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "archive path is empty",
        ));
    }
    Ok(relative)
}

/// Checks that every directory from `root` down to the parent of `relative` exists and is not
/// a symlink, so that `root.join(relative)` stays inside `root`. With `create`, makes the
/// missing ones.
fn check_archive_parents(root: &Path, relative: &Path, create: bool) -> std::io::Result<()> {
    let mut current = root.to_path_buf();
    let Some(parent) = relative.parent() else {
        return Ok(());
    };
    for part in parent.components() {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{} is not a directory", current.display()),
                ));
            }
            Err(e) if create && e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current)?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Writes a copy of the archive member `target`, already extracted under `root`, to the archive
/// path `path`, in place of a hard link between them. The copy keeps the target's permissions
/// and modification time, which the link would have shared. Fails rather than write more than
/// `limit` bytes. Returns the number of bytes copied.
fn copy_hard_link_target(
    root: &Path,
    path: &Path,
    target: &Path,
    limit: u64,
) -> std::io::Result<u64> {
    let source_relative = archive_relative_path(target)?;
    let output_relative = archive_relative_path(path)?;
    check_archive_parents(root, &source_relative, false)?;
    let source = root.join(&source_relative);
    let source_meta = fs::symlink_metadata(&source)?;
    if !source_meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "hard link target is not a regular file earlier in the archive",
        ));
    }
    if source_meta.len() > limit {
        return Err(extract_limit_error(limit));
    }
    check_archive_parents(root, &output_relative, true)?;
    let output = root.join(&output_relative);
    match fs::symlink_metadata(&output) {
        Ok(meta) if meta.is_dir() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "a directory is in the way",
            ));
        }
        Ok(meta) => {
            // A symlink in the way is replaced, not followed, whatever it points at. Any
            // other file must not be the target itself under another spelling.
            if !meta.file_type().is_symlink()
                && fs::canonicalize(&output)? == fs::canonicalize(&source)?
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "hard link names itself",
                ));
            }
            fs::remove_file(&output)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut source_file = File::open(&source)?;
    let mut output_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&output)?;
    let result = (|| {
        let copied = std::io::copy(&mut (&mut source_file).take(limit), &mut output_file)?;
        let meta = source_file.metadata()?;
        output_file.set_permissions(meta.permissions())?;
        output_file.set_modified(meta.modified()?)?;
        Ok(copied)
    })();
    // A copy that failed partway is not left behind, where another copy could take it for
    // the whole file. Closed first: Windows does not remove an open file.
    drop(output_file);
    if result.is_err() {
        let _ = fs::remove_file(&output);
    }
    result
}

/// Whether `path` names an AppleDouble sidecar (`._<name>`), which bsdtar on macOS writes to
/// carry a file's xattrs, such as the code signatures of a signed `.app` bundle.
fn is_appledouble_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("._"))
        // `._.` and `._..` would name the directory itself or its parent.
        .is_some_and(|described| !matches!(described, "" | "." | ".."))
}

thread_local! {
    static MERGE_APPLEDOUBLE: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// Run `f`, whose tar extractions on this thread remove AppleDouble sidecars on macOS too, as
/// they do elsewhere, instead of folding them into the files they describe. For unpacking an
/// artifact only to take its digest: folding them in would apply a stand-in's made-up
/// attributes, and the digest does not hold attributes anyway.
pub fn without_appledouble_merge<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            MERGE_APPLEDOUBLE.set(self.0);
        }
    }
    let _restore = Restore(MERGE_APPLEDOUBLE.replace(false));
    f()
}

/// The AppleDouble sidecars under `dir`, each with the file it describes: files named
/// `._<name>` next to an existing `<name>` that start with the AppleDouble magic number. A
/// file that is not valid AppleDouble, or that has no file to describe, is not one. A
/// directory that cannot be listed is passed over rather than failing the unpack.
fn appledouble_sidecars(dir: &Path) -> Result<Vec<(PathBuf, PathBuf)>> {
    // AppleDouble magic number, big endian.
    const MAGIC: [u8; 4] = [0x00, 0x05, 0x16, 0x07];
    let mut sidecars = vec![];
    for entry in WalkDir::new(dir).into_iter().filter_map(|entry| entry.ok()) {
        if !entry.file_type().is_file() || !is_appledouble_name(entry.path()) {
            continue;
        }
        let sidecar = entry.into_path();
        let name = sidecar.file_name().unwrap().to_string_lossy();
        let target = sidecar.with_file_name(&name[2..]);
        if target.symlink_metadata().is_err() {
            continue;
        }
        let mut magic = [0u8; 4];
        if File::open(&sidecar)
            .and_then(|mut f| f.read_exact(&mut magic))
            .is_err()
            || magic != MAGIC
        {
            continue;
        }
        sidecars.push((sidecar, target));
    }
    Ok(sidecars)
}

/// Removes each AppleDouble sidecar under `dir`, as macOS `tar` does after folding it into the
/// file it describes. Elsewhere the sidecars carry nothing a tool reads, and removing them
/// makes an unpack leave the same files on every OS, which `mise.lock` install digests rely
/// on.
fn remove_appledouble_files(dir: &Path) -> Result<()> {
    for (sidecar, _) in appledouble_sidecars(dir)? {
        if let Err(e) = remove_file(&sidecar) {
            warn!("failed to remove {}: {e:#}", display_path(&sidecar));
        }
    }
    Ok(())
}

/// Off macOS the sidecars are removed: see [`remove_appledouble_files`].
#[cfg(not(target_os = "macos"))]
fn merge_appledouble_files(dir: &Path) -> Result<()> {
    remove_appledouble_files(dir)
}

/// Folds each AppleDouble sidecar under `dir` into the file it describes and removes it, as
/// macOS `tar` does. Left as plain files, the sidecars are extra files inside a signed bundle,
/// which invalidates its seal so that macOS kills the binary on launch. A sidecar that cannot
/// be folded in is removed all the same, so that an unpack leaves the same files on every OS.
#[cfg(target_os = "macos")]
fn merge_appledouble_files(dir: &Path) -> Result<()> {
    use std::ffi::CString;

    if !MERGE_APPLEDOUBLE.get() {
        return remove_appledouble_files(dir);
    }
    for (sidecar, target) in appledouble_sidecars(dir)? {
        let from = CString::new(sidecar.as_os_str().as_bytes())?;
        let to = CString::new(target.as_os_str().as_bytes())?;
        let flags = nix::libc::COPYFILE_UNPACK
            | nix::libc::COPYFILE_NOFOLLOW
            | nix::libc::COPYFILE_ACL
            | nix::libc::COPYFILE_XATTR;
        // SAFETY: both paths are NUL-terminated and outlive the call, and a null state is allowed.
        let rc =
            unsafe { nix::libc::copyfile(from.as_ptr(), to.as_ptr(), std::ptr::null_mut(), flags) };
        if rc != 0 {
            warn!(
                "failed to apply {} to {}: {}",
                display_path(&sidecar),
                display_path(&target),
                std::io::Error::last_os_error()
            );
        }
        if let Err(e) = remove_file(&sidecar) {
            warn!("failed to remove {}: {e:#}", display_path(&sidecar));
        }
    }
    Ok(())
}

/// The decoded tar stream of `archive`, bounded by [`extract_limit`]. Sparse
/// members are the exception: jdx-tar makes up their holes itself, and writes
/// them as holes, so they never pass through this reader.
fn open_tar(format: ExtractionFormat, archive: &Path) -> Result<Box<dyn std::io::Read>> {
    let f = File::open(archive)?;
    let tar: Box<dyn std::io::Read> = match format {
        // TODO: we probably shouldn't assume raw is tar.gz, but this was to retain existing behavior
        ExtractionFormat::TarGz | ExtractionFormat::Raw => Box::new(GzDecoder::new(f)),
        ExtractionFormat::TarXz => Box::new(xz2::read::XzDecoder::new(f)),
        ExtractionFormat::TarBz2 => Box::new(BzDecoder::new(f)),
        ExtractionFormat::TarZst => Box::new(zstd_decoder(f)?),
        ExtractionFormat::Tar => Box::new(f),
        ExtractionFormat::TarBr | ExtractionFormat::TarLz4 | ExtractionFormat::TarSz => {
            bail!("{format} format not supported")
        }
        ExtractionFormat::Gz
        | ExtractionFormat::Xz
        | ExtractionFormat::Bz2
        | ExtractionFormat::Zst
        | ExtractionFormat::Br
        | ExtractionFormat::Lz4
        | ExtractionFormat::Sz => {
            bail!("{} is not a tar archive", format)
        }
        ExtractionFormat::Zip => bail!("zip format not supported"),
        ExtractionFormat::SevenZip => bail!("7z format not supported"),
        ExtractionFormat::Rar => bail!("rar format not supported"),
        ExtractionFormat::Msi => bail!("msi format not supported"),
        ExtractionFormat::Dmg | ExtractionFormat::Pkg => bail!("{format} is not a tar archive"),
    };
    Ok(Box::new(LimitedReader::for_input(archive, tar)?))
}

fn reset_dir_mtime_to_now(dir: &Path) -> Result<()> {
    let now = SystemTime::now();
    for entry in WalkDir::new(dir) {
        let entry = entry?;
        if entry.file_type().is_file() {
            set_times(entry.path(), Some(now), Some(now))?;
        }
    }
    Ok(())
}

fn strip_archive_path_components(dir: &Path, strip_depth: usize) -> Result<()> {
    if strip_depth == 0 {
        return Ok(());
    }
    if strip_depth > 1 {
        bail!("strip-components > 1 is not supported");
    }

    let top_level_paths = ls(dir)?;

    for path in top_level_paths {
        if !path.symlink_metadata()?.is_dir() {
            continue;
        }

        // rename the directory to a temp name to avoid conflicts when moving files
        let temp_path = path.with_file_name(format!(
            "{}_tmp_strip",
            path.file_name().unwrap().to_string_lossy()
        ));
        do_rename(&path, &temp_path)?;

        for entry in ls(&temp_path)? {
            if let Some(file_name) = entry.file_name() {
                let dest_path = dir.join(file_name);
                do_rename(&entry, &dest_path)?;
            } else {
                continue;
            }
        }

        remove_dir(temp_path)?;
    }
    Ok(())
}

/// Extracts `zip` into `dest`, giving directories the archive has no mode for
/// the permissions of any new directory.
///
/// `ZipArchive::extract` creates a missing parent directory as 0700 and only
/// widens the ones that have an entry of their own, so without this other users
/// cannot reach what such a directory holds.
///
/// `vfox` has the same code in `unzip.rs`: it does not depend on this crate.
fn extract_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    dest: &Path,
) -> zip::result::ZipResult<()> {
    #[cfg(unix)]
    let dirs = new_dirs_without_mode(zip, dest)?;
    // Asked before extracting, while the archive has not yet made any existing
    // directory read-only.
    #[cfg(unix)]
    let mut defaults = std::collections::HashMap::new();
    #[cfg(unix)]
    sample_default_modes(dest, &dirs, &mut defaults)?;
    extract_without_absolute_links(zip, dest)?;
    // And after, for `dest` if it was not there and for directories that
    // extracting made writable.
    #[cfg(unix)]
    {
        sample_default_modes(dest, &dirs, &mut defaults)?;
        set_default_dir_modes(dest, &dirs, &defaults)?;
    }
    Ok(())
}

/// Extracts `zip` into `dest` without the links that name an absolute path,
/// such as one to a system library, and warns about those.
///
/// `ZipArchive::extract` refuses an archive with such a link. mise does not
/// make the link: an installed tool may not link out of its directory, whatever
/// format it came in. The rest is still extracted with the checks of the zip
/// crate, which refuses a relative link that leads out of `dest`.
fn extract_without_absolute_links<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    dest: &Path,
) -> zip::result::ZipResult<()> {
    /// How many of the links the warning names.
    const NAMED: usize = 5;

    let mut left_out = 0;
    let mut named = vec![];
    for i in 0..zip.len() {
        if let Some((name, target)) = link_entry(zip, i)?
            && is_absolute_link(&target)
        {
            left_out += 1;
            if named.len() < NAMED {
                // Quoted, as both come from the archive.
                named.push(format!("{name:?} -> {target:?}"));
            }
        }
    }
    if left_out == 0 {
        return zip.extract(dest);
    }
    let more = match left_out - named.len() {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    warn!(
        "left out links to absolute paths when extracting a zip archive into {}: {}{more}",
        dest.display(),
        named.join(", "),
    );

    // The zip crate can only leave out every link, so the others follow once all
    // files are there, each as an archive of its own.
    let without_links = zip::read::ExtractOptions::default()
        .symlink_action(zip::read::SymlinkExtractAction::NoExtract);
    zip.extract_with_options(dest, without_links)?;
    for i in 0..zip.len() {
        if let Some((name, target)) = link_entry(zip, i)?
            && !is_absolute_link(&target)
        {
            let mut link = zip::ZipWriter::new(std::io::Cursor::new(vec![]));
            link.add_symlink(name, target, zip::write::SimpleFileOptions::default())?;
            link.finish_into_readable()?.extract(dest)?;
        }
    }
    Ok(())
}

/// The name and target of entry `i` of `zip` if it is a link.
fn link_entry<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    i: usize,
) -> zip::result::ZipResult<Option<(String, String)>> {
    use std::io::Read;
    /// The longest target `ZipArchive::extract` accepts.
    const MAX_TARGET: u64 = 4096;

    if !zip.by_index_data(i)?.is_symlink() {
        return Ok(None);
    }
    let mut entry = zip.by_index(i)?;
    let name = entry.name()?.into_owned();
    let mut target = String::new();
    // A longer one is cut short here and then refused by `extract`.
    entry
        .by_ref()
        .take(MAX_TARGET)
        .read_to_string(&mut target)?;
    Ok(Some((name, target)))
}

/// Whether a link to `target` is resolved from a root and not from where the
/// link is. On Windows that includes `\\dir` and `C:dir`.
fn is_absolute_link(target: &str) -> bool {
    use std::path::Component;
    matches!(
        Path::new(target).components().next(),
        Some(Component::Prefix(_) | Component::RootDir)
    )
}

/// The directories, relative to `dest`, that extracting `zip` will create
/// without a mode stored in the archive, each with its nearest ancestor that is
/// already there (empty for `dest` itself).
#[cfg(unix)]
fn new_dirs_without_mode<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    dest: &Path,
) -> zip::result::ZipResult<std::collections::BTreeMap<std::path::PathBuf, std::path::PathBuf>> {
    let mut dirs = std::collections::BTreeSet::new();
    let mut with_mode = std::collections::HashSet::new();
    for i in 0..zip.len() {
        let entry = zip.by_index_raw(i)?;
        // Where `extract` writes the entry. It reads names with Windows rules
        // on every host, so `\` separates directories too.
        let Some(path) = entry.enclosed_name() else {
            continue;
        };
        let parents = path.ancestors().skip(1);
        dirs.extend(
            parents
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf),
        );
        if entry.is_dir() && !entry.is_symlink() && !path.as_os_str().is_empty() {
            if entry.unix_mode().is_some() {
                with_mode.insert(path);
            } else {
                dirs.insert(path);
            }
        }
    }
    let missing = |dir: &Path| {
        matches!(
            dest.join(dir).symlink_metadata(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound
        )
    };
    // A directory that is already there keeps its permissions.
    Ok(dirs
        .into_iter()
        .filter(|dir| !with_mode.contains(dir) && missing(dir))
        .map(|dir| {
            let existing = dir
                .ancestors()
                .skip(1)
                .find(|a| a.as_os_str().is_empty() || !missing(a))
                .map(Path::to_path_buf)
                .unwrap_or_default();
            (dir, existing)
        })
        .collect())
}

/// Adds the permissions of a new directory under each of the existing
/// directories in `dirs` that `defaults` lacks: 0777 masked by the umask, or by
/// the default ACL, which differs from directory to directory and is inherited
/// by everything created below. One that cannot be written to is left out.
#[cfg(unix)]
fn sample_default_modes(
    dest: &Path,
    dirs: &std::collections::BTreeMap<std::path::PathBuf, std::path::PathBuf>,
    defaults: &mut std::collections::HashMap<std::path::PathBuf, u32>,
) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    for existing in dirs.values() {
        // Not there yet, or behind a link that could lead out of `dest`.
        let below_dest = existing
            .ancestors()
            .filter(|a| !a.as_os_str().is_empty())
            .all(|a| dest.join(a).symlink_metadata().is_ok_and(|m| m.is_dir()));
        if defaults.contains_key(existing) || !dest.is_dir() || !below_dest {
            continue;
        }
        // Read from a probe directory, because the umask cannot be read without
        // changing it for every thread.
        let probe = tempfile::Builder::new()
            .prefix(".zip-mode-")
            .permissions(std::fs::Permissions::from_mode(0o777))
            .tempdir_in(dest.join(existing));
        match probe {
            Ok(probe) => {
                let mode = probe.path().symlink_metadata()?.permissions().mode();
                defaults.insert(existing.clone(), mode & 0o777);
            }
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Gives each of `dirs` that `extract` left owner-only the mode `defaults` has
/// for the existing directory above it.
#[cfg(unix)]
fn set_default_dir_modes(
    dest: &Path,
    dirs: &std::collections::BTreeMap<std::path::PathBuf, std::path::PathBuf>,
    defaults: &std::collections::HashMap<std::path::PathBuf, u32>,
) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    // Children before parents.
    for (dir, existing) in dirs.iter().rev() {
        let Some(default) = defaults.get(existing) else {
            continue;
        };
        let path = dest.join(dir);
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            // Not created, or below a directory whose stored mode bars the way.
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                continue;
            }
            Err(err) => return Err(err),
        };
        let mode = metadata.permissions().mode() & 0o7777;
        if metadata.is_dir() && mode & 0o777 == 0o700 {
            // Keeps setgid inherited from the parent.
            let mode = (mode & 0o7000) | default | 0o700;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(())
}

pub fn unzip(archive: &Path, dest: &Path, opts: &ExtractOptions<'_>) -> Result<()> {
    // TODO: show progress
    debug!("unzip {} -d {}", archive.display(), dest.display());
    if let Some(pr) = &opts.pr {
        pr.set_message(format!(
            "extract {}",
            archive.file_name().unwrap().to_string_lossy()
        ));
    }
    run_blocking(|| {
        let mut zip = ZipArchive::new(File::open(archive)?)
            .wrap_err_with(|| format!("failed to open zip archive: {}", display_path(archive)))?;
        let err = || format!("failed to extract zip archive: {}", display_path(archive));
        // The zip crate fails an entry that unpacks to more than the size its
        // central directory record declares, so those sizes bound what
        // `extract` writes, even when several records share one member.
        let limit = extract_limit(archive)?;
        let mut declared = 0u64;
        for i in 0..zip.len() {
            declared = declared.saturating_add(zip.by_index_raw(i).wrap_err_with(err)?.size());
            if declared > limit {
                return Err(jdx_err::Report::new(extract_limit_error(limit)).wrap_err(err()));
            }
        }
        extract_zip(&mut zip, dest).wrap_err_with(err)?;

        if !opts.preserve_mtime {
            reset_dir_mtime_to_now(dest)?;
        }

        strip_archive_path_components(dest, opts.strip_components).wrap_err_with(|| {
            format!(
                "failed to strip path components from zip archive: {}",
                display_path(archive)
            )
        })
    })
}

/// Volume metadata that macOS and disk-image tools leave at a DMG's root. It is
/// never part of an artifact, and some of it cannot be read: `.Trashes` ships
/// with mode 0333 in some images. This is Homebrew's `DMG_METADATA` list.
const DMG_VOLUME_METADATA: &[&str] = &[
    ".background",
    ".com.apple.timemachine.donotpresent",
    ".com.apple.timemachine.supported",
    ".DocumentRevisions-V100",
    ".DS_Store",
    ".fseventsd",
    ".MobileBackups",
    ".Spotlight-V100",
    ".TemporaryItems",
    ".Trashes",
    ".VolumeIcon.icns",
    ".HFS+ Private Directory Data\r",
    ".HFS+ Private Data\r",
];

fn copy_dmg_volume(
    volume: &Path,
    dest: &Path,
    pr: Option<&dyn SingleReport>,
    tool_archive: bool,
) -> Result<()> {
    // App bundles are directories and cask preflight can rely on their xattrs.
    let progress = pr.map(|pr| (pr, "from disk image"));
    let links = if tool_archive {
        absolute_root_links(volume)?
    } else {
        vec![]
    };
    let mut skip = DMG_VOLUME_METADATA.to_vec();
    skip.extend(links.iter().map(String::as_str));
    copy_dir_all_preserve_symlinks_skipping(volume, dest, &skip, true, progress, tool_archive)
}

/// The names of the links at the root of `dir` that point to an absolute path.
fn absolute_root_links(dir: &Path) -> Result<Vec<String>> {
    let mut names = vec![];
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_symlink()
            && fs::read_link(entry.path())?.has_root()
            && let Some(name) = entry.file_name().to_str()
        {
            names.push(name.to_string());
        }
    }
    Ok(names)
}

#[cfg(target_os = "macos")]
fn copy_directory_xattrs(from: &Path, to: &Path) -> Result<()> {
    use std::ffi::CString;

    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    let flags = nix::libc::COPYFILE_XATTR | nix::libc::COPYFILE_NOFOLLOW;
    // SAFETY: both paths are NUL-terminated and outlive the call, and a null state is allowed.
    let result =
        unsafe { nix::libc::copyfile(from.as_ptr(), to.as_ptr(), std::ptr::null_mut(), flags) };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

/// Whole-disk devices that `hdiutil info` reports as still attached from `archive`.
///
/// An interrupted extraction leaves its image attached, and attaching the same image again
/// fails with "Resource busy". In the text output each image block starts with an
/// `image-path` line, followed by one line per entity; the first `/dev/diskN` is the disk.
fn dmg_attached_devices(info: &str, archive: &Path) -> Vec<String> {
    let archive = canonicalize_or_self(archive);
    let mut devices = vec![];
    let mut matches = false;
    let mut found_device = false;
    for line in info.lines() {
        if let Some(path) = line.strip_prefix("image-path") {
            let path = path.trim_start().trim_start_matches(':').trim();
            matches = paths_eq(&canonicalize_or_self(Path::new(path)), &archive);
            found_device = false;
        } else if matches
            && !found_device
            && let Some(dev) = line.split_whitespace().next()
            && dev.starts_with("/dev/disk")
        {
            devices.push(dev.to_string());
            found_device = true;
        }
    }
    devices
}

/// Whether DMGs are detached with `diskutil eject`, which macOS 27 asks for: every
/// `hdiutil detach` there prints a deprecation warning. Older releases keep `hdiutil`.
fn diskutil_replaces_hdiutil_detach() -> bool {
    static REPLACES: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        cfg!(target_os = "macos")
            && cmd!("/usr/bin/sw_vers", "-productVersion")
                .read()
                .is_ok_and(|version| macos_major_version(&version).is_some_and(|v| v >= 27))
    });
    *REPLACES
}

fn macos_major_version(version: &str) -> Option<u32> {
    version.trim().split('.').next()?.parse().ok()
}

/// Detaches the disk image behind `target`, a mount point or a whole-disk device.
/// Falls back to `hdiutil` if `diskutil` fails.
fn detach_dmg(target: &OsStr, force: bool, use_diskutil: bool) -> std::io::Result<()> {
    let force_arg = |arg: &'static str| force.then(|| OsString::from(arg));
    if use_diskutil {
        let mut args = vec![OsString::from("eject")];
        args.extend(force_arg("force"));
        args.push(target.to_owned());
        match duct::cmd("diskutil", args)
            .stderr_to_stdout()
            .stdout_capture()
            .unchecked()
            .run()
        {
            Ok(output) if output.status.success() => return Ok(()),
            Ok(output) => debug!(
                "diskutil eject failed: {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stdout).trim()
            ),
            Err(err) => debug!("failed to run diskutil eject: {err}"),
        }
    }
    let mut args = vec![OsString::from("detach")];
    args.extend(force_arg("-force"));
    args.push(target.to_owned());
    duct::cmd("hdiutil", args).run()?;
    Ok(())
}

fn detach_stale_dmg(archive: &Path, use_diskutil: bool) {
    let output = match std::process::Command::new("hdiutil").arg("info").output() {
        Ok(output) if output.status.success() => output,
        Ok(output) => {
            debug!("hdiutil info failed: {}", output.status);
            return;
        }
        Err(err) => {
            debug!("failed to run hdiutil info: {err}");
            return;
        }
    };
    let info = String::from_utf8_lossy(&output.stdout);
    for dev in dmg_attached_devices(&info, archive) {
        debug!("detaching {dev} (left attached by an interrupted run)");
        if let Err(err) = detach_dmg(OsStr::new(&dev), true, use_diskutil) {
            debug!("failed to detach stale DMG {dev}: {err}");
        }
    }
}

pub fn un_dmg(archive: &Path, dest: &Path, pr: Option<&dyn SingleReport>) -> Result<()> {
    un_dmg_detaching_with(archive, dest, pr, diskutil_replaces_hdiutil_detach(), false)
}

fn un_dmg_detaching_with(
    archive: &Path,
    dest: &Path,
    pr: Option<&dyn SingleReport>,
    use_diskutil: bool,
    // Unpacking a tool: the size limit applies, and the links out of the image
    // that its window shows, such as `Applications`, stay behind.
    tool_archive: bool,
) -> Result<()> {
    debug!(
        "hdiutil attach -quiet -nobrowse -mountpoint {} {}",
        dest.display(),
        archive.display()
    );
    run_blocking(|| {
        // Hold a lock on the archive so another live extraction of the same image is never
        // mistaken for an interrupted one by `detach_stale_dmg`.
        // The lock sits next to the archive, not in the cache dir, so processes with different
        // MISE_CACHE_DIRs still coordinate on the same image.
        // Canonicalized so a symlink to the archive shares its lock.
        let mut lock_path = canonicalize_or_self(archive).into_os_string();
        lock_path.push(".lock");
        let _lock = crate::lock_file::LockFile::at(Path::new(&lock_path)).lock()?;
        detach_stale_dmg(archive, use_diskutil);
        if let Some(pr) = pr {
            // macOS verifies the image while attaching it, which takes a while for a big one.
            pr.set_message("open disk image".to_string());
        }
        let tmp = tempfile::TempDir::new()?;
        cmd!(
            "hdiutil",
            "attach",
            "-quiet",
            "-nobrowse",
            "-mountpoint",
            tmp.path(),
            archive.to_path_buf()
        )
        // Display licenses without an interactive pager before accepting them.
        .env("PAGER", "cat")
        // DMGs can require license acceptance even with -quiet. Supply one
        // answer directly so unattended installs do not wait for terminal input.
        .stdin_bytes("Y\n")
        .run()?;
        let copy_result = if tool_archive {
            // Before anything is copied out of the image.
            ensure_tree_within_extract_limit(archive, tmp.path(), DMG_VOLUME_METADATA)
                .and_then(|()| copy_dmg_volume(tmp.path(), dest, pr, true))
        } else {
            copy_dmg_volume(tmp.path(), dest, pr, false)
        };
        let detach_result = detach_dmg(tmp.path().as_os_str(), false, use_diskutil);
        match (copy_result, detach_result) {
            (Err(copy_err), Err(detach_err)) => Err(copy_err)
                .wrap_err_with(|| format!("additionally failed to detach DMG: {detach_err}")),
            (Err(copy_err), _) => Err(copy_err),
            (Ok(()), Err(detach_err)) => Err(detach_err.into()),
            (Ok(()), Ok(())) => Ok(()),
        }
    })
}

pub fn un_pkg(archive: &Path, dest: &Path) -> Result<()> {
    debug!(
        "pkgutil --expand-full {} {}",
        archive.display(),
        dest.display()
    );
    run_blocking(|| cmd!("pkgutil", "--expand-full", archive, dest).run())?;
    Ok(())
}

/// Roughly what sevenz-rust2 allocates for each byte of a 7z header: it holds
/// the whole header in memory and sizes its tables of entries by the header's
/// length.
const SEVENZ_HEADER_MEMORY_RATIO: u64 = 100;

/// Fails when reading the header of the 7z file `archive` could take more
/// memory than [`extract_limit`] lets the archive unpack to. A 7z header may be
/// stored packed, and sevenz-rust2 unpacks it into memory, up to the size the
/// archive declares for it, before it yields the first entry, so those bytes
/// never pass through a [`LimitedReader`]. A header that is not packed needs no
/// check: it is part of the download.
fn ensure_7z_header_within_limit(archive: &Path) -> Result<()> {
    const SIGNATURE_HEADER_LEN: u64 = 32;
    const ENCODED_HEADER: u8 = 0x17;

    let limit = extract_limit(archive)?;
    if limit == u64::MAX {
        return Ok(());
    }
    let mut file = File::open(archive)?;
    let len = file.metadata()?.len();
    if len < SIGNATURE_HEADER_LEN {
        return Ok(()); // not a 7z archive, which sevenz-rust2 reports
    }
    // Signature, version and a CRC, then the start header: the offset (from
    // here), length and CRC of the header.
    let mut start = [0; SIGNATURE_HEADER_LEN as usize];
    file.read_exact(&mut start)?;
    if start[8..].iter().all(|b| *b == 0) {
        // sevenz-rust2 would search the end of the file for something that
        // looks like a header and unpack that.
        bail!("7z archive has no start header");
    }
    let offset = u64::from_le_bytes(start[12..20].try_into().unwrap());
    let size = u64::from_le_bytes(start[20..28].try_into().unwrap());
    let pos = SIGNATURE_HEADER_LEN.saturating_add(offset);
    if size == 0 || pos.saturating_add(size) > len {
        return Ok(()); // no header inside the file, which sevenz-rust2 reports
    }
    let mut id = [0];
    file.seek(SeekFrom::Start(pos))?;
    file.read_exact(&mut id)?;
    if id[0] != ENCODED_HEADER {
        return Ok(());
    }
    // All that a packed header leaves in the file is where its packed bytes
    // are and how to unpack them.
    let mut streams_info = Vec::new();
    file.take(size - 1).read_to_end(&mut streams_info)?;
    let Some(unpacked) = sevenz_packed_header_unpack_size(&streams_info) else {
        bail!("7z archive has a malformed packed header");
    };
    let max = limit / SEVENZ_HEADER_MEMORY_RATIO;
    if unpacked > max {
        bail!(
            "7z header unpacks to {unpacked} bytes, over the {max} that the extract_max_ratio setting allows"
        );
    }
    Ok(())
}

/// The most bytes that `streams_info`, which is what a packed 7z header leaves
/// in place of itself, says a coder of its first folder produces. That folder
/// is the one sevenz-rust2 unpacks to get the header. `None` if the streams
/// info is malformed; this reads what sevenz-rust2 reads, in the same order,
/// and rejects nothing that it accepts.
fn sevenz_packed_header_unpack_size(streams_info: &[u8]) -> Option<u64> {
    const END: u8 = 0x00;
    const PACK_INFO: u8 = 0x06;
    const UNPACK_INFO: u8 = 0x07;
    const SIZE: u8 = 0x09;
    const CRC: u8 = 0x0a;
    const FOLDER: u8 = 0x0b;
    const CODERS_UNPACK_SIZE: u8 = 0x0c;
    // sevenz-rust2, like 7-Zip, accepts this many coders and this many input
    // streams in a folder.
    const MAX_FOLDER_STREAMS: u64 = 64;

    struct Reader<'a>(&'a [u8]);
    impl Reader<'_> {
        fn skip(&mut self, n: u64) -> Option<()> {
            self.0 = self.0.get(usize::try_from(n).ok()?..)?;
            Some(())
        }
        fn byte(&mut self) -> Option<u8> {
            let (byte, rest) = self.0.split_first()?;
            self.0 = rest;
            Some(*byte)
        }
        /// A 7z number: as many bytes follow the first, least significant
        /// first, as it has leading one bits, and its other bits are the most
        /// significant ones.
        fn number(&mut self) -> Option<u64> {
            let first = u64::from(self.byte()?);
            let mut value = 0;
            for i in 0..8 {
                let mask = 0x80 >> i;
                if first & mask == 0 {
                    return Some(value | ((first & (mask - 1)) << (8 * i)));
                }
                value |= u64::from(self.byte()?) << (8 * i);
            }
            Some(value)
        }
    }

    let mut r = Reader(streams_info);
    let mut id = r.byte()?;
    if id == PACK_INFO {
        r.number()?; // where the packed streams start
        let streams = r.number()?;
        id = r.byte()?;
        if id == SIZE {
            for _ in 0..streams {
                r.number()?;
            }
            id = r.byte()?;
        }
        if id == CRC {
            // Every stream has a CRC, or a bit for each stream says whether it has.
            let mut crcs = streams;
            if r.byte()? == 0 {
                crcs = 0;
                let mut bits = 0;
                for i in 0..streams {
                    if i % 8 == 0 {
                        bits = r.byte()?;
                    }
                    crcs += u64::from((bits >> (7 - i % 8)) & 1);
                }
            }
            r.skip(crcs.checked_mul(4)?)?;
            id = r.byte()?;
        }
        if id != END {
            return None;
        }
        id = r.byte()?;
    }
    if id != UNPACK_INFO || r.byte()? != FOLDER {
        return None;
    }
    let folders = r.number()?;
    if r.byte()? != 0 {
        return None; // folders stored outside the header
    }
    let mut first_folder_coders = None;
    for _ in 0..folders {
        let coders = r.number()?;
        if coders == 0 || coders > MAX_FOLDER_STREAMS {
            return None;
        }
        let mut in_streams = 0u64;
        for _ in 0..coders {
            let flags = r.byte()?;
            r.skip((flags & 0x0f).into())?; // the method's id
            if flags & 0x10 == 0 {
                in_streams += 1;
            } else {
                in_streams = in_streams.checked_add(r.number()?)?;
                if r.number()? != 1 {
                    return None; // a coder has one output stream
                }
            }
            if in_streams > MAX_FOLDER_STREAMS {
                return None;
            }
            if flags & 0x20 != 0 {
                let properties = r.number()?;
                r.skip(properties)?;
            }
            if flags & 0x80 != 0 {
                return None; // alternative methods
            }
        }
        // All coders but the last feed another one, through a bind pair of two
        // stream indexes. The input streams that are left are packed streams,
        // and are listed when there are several.
        let bind_pairs = coders - 1;
        for _ in 0..bind_pairs * 2 {
            r.number()?;
        }
        let packed_streams = in_streams.checked_sub(bind_pairs).filter(|n| *n > 0)?;
        if packed_streams > 1 {
            for _ in 0..packed_streams {
                r.number()?;
            }
        }
        first_folder_coders.get_or_insert(coders);
    }
    if r.byte()? != CODERS_UNPACK_SIZE {
        return None;
    }
    let mut unpack_size = 0;
    for _ in 0..first_folder_coders? {
        unpack_size = unpack_size.max(r.number()?);
    }
    Some(unpack_size)
}

pub fn un7z(archive: &Path, dest: &Path, opts: &ExtractOptions<'_>) -> Result<()> {
    if let Some(pr) = &opts.pr {
        pr.set_message(format!(
            "extract {}",
            archive.file_name().unwrap().to_string_lossy()
        ));
    }
    // sevenz-rust2 rejects any `..` in an entry's destination path, but `dest`
    // can legitimately contain one (e.g. a localized mise under `tools/../.mise`).
    let resolved_dest;
    let dest = if dest
        .components()
        .any(|c| c == std::path::Component::ParentDir)
    {
        // canonicalize follows symlinks, so `..` means what the caller's path means
        create_dir_all(dest)?;
        resolved_dest = dest
            .canonicalize()
            .wrap_err_with(|| format!("failed to resolve {}", display_path(dest)))?;
        &resolved_dest
    } else {
        dest
    };
    run_blocking(|| {
        ensure_7z_header_within_limit(archive)?;
        let limit = extract_limit(archive)?;
        let mut remaining = limit;
        sevenz_rust2::decompress_file_with_extract_fn(archive, dest, |entry, reader, _| {
            let dest_path = dest.join(
                sanitize_7z_entry_path(entry.name())
                    .map_err(|err| sevenz_rust2::Error::Other(format!("{err:#}").into()))?,
            );
            // One budget across entries, not one per entry.
            let mut reader = LimitedReader {
                inner: reader,
                limit,
                remaining,
            };
            let extracted = sevenz_rust2::default_entry_extract_fn(entry, &mut reader, &dest_path);
            remaining = reader.remaining;
            extracted
        })
        .wrap_err_with(|| format!("failed to extract 7z archive: {}", display_path(archive)))?;

        if !opts.preserve_mtime {
            reset_dir_mtime_to_now(dest)?;
        }

        strip_archive_path_components(dest, opts.strip_components).wrap_err_with(|| {
            format!(
                "failed to strip path components from 7z archive: {}",
                display_path(archive)
            )
        })
    })
}

/// Whether `name` is a plain file name: exactly one normal path component, with
/// no separators, parent/root components, or drive prefixes on any platform.
/// Use to validate user-supplied names (e.g. `bin`, `rename_exe`, `filter_bins`
/// tool options) before joining them onto a directory, so a value like
/// `../evil` or `/abs/path` cannot escape it.
pub fn is_plain_file_name(name: &str) -> bool {
    // Reject both separators explicitly: `\` is a legal file-name character on
    // Unix, but these names come from cross-platform config.
    if name.contains('/') || name.contains('\\') {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    )
}

/// Whether `path` is a non-empty relative path containing only normal
/// components. Both slash styles are treated as separators so config values are
/// validated consistently across platforms.
pub fn is_safe_relative_path(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let normalized = path.replace('\\', "/");
    let bytes = normalized.as_bytes();
    if normalized.starts_with('/')
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
    {
        return false;
    }
    let mut components = Path::new(&normalized).components();
    matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.all(|component| matches!(component, std::path::Component::Normal(_)))
}

/// Fails if a symlink under `root` points outside of it.
///
/// Archive extraction keeps symlink entries whatever their target, and the steps
/// that run after it (renaming or chmodding the binary, creating `.mise-bins`,
/// writing state files) open paths below the install directory by name, which
/// follows those links. Call this on an extracted tree before any such step.
///
/// Each target is resolved component by component, following every link on the
/// way, so chains and links through linked directories are checked; components
/// that do not exist are taken as written.
///
/// On Unix, an absolute link whose target (read as a path below `root`) exists
/// inside the tree is first rewritten to a relative link, because packages that
/// ship an `/opt/<name>` tree link into it with absolute paths. The rewritten
/// link is checked like any other, and an absolute link to a path that is not in
/// the tree is left as it is and refused.
///
/// A link that needs more than 40 links to resolve is refused, like the kernel
/// refuses to open it. The work for the whole tree is bounded by
/// [`LINK_CHECK_STEPS`]; a tree that needs more is refused.
pub fn ensure_symlinks_stay_within(root: &Path) -> Result<()> {
    ensure_symlinks_stay_within_steps(root, LINK_CHECK_STEPS)
}

/// The work one [`ensure_symlinks_stay_within`] call may do, counted in path
/// components walked, queued or looked up and directory entries visited. An
/// ordinary link costs a few dozen, so a tree with hundreds of thousands of
/// links fits; a crafted one whose links make every check walk thousands of
/// components does not.
const LINK_CHECK_STEPS: u64 = 20_000_000;

fn ensure_symlinks_stay_within_steps(root: &Path, mut steps: u64) -> Result<()> {
    if fs::symlink_metadata(root)?.file_type().is_symlink() {
        bail!("{} is a symlink", display_path(root));
    }
    let over_budget = || link_check_over_budget(root);
    #[cfg(unix)]
    rebase_absolute_symlinks_into_tree(root, &mut steps)?;
    let real_root = root.canonicalize()?;
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if !spend_link_check_steps(&mut steps, 1) {
                return Err(over_budget());
            }
            let kind = fs::symlink_metadata(&path)?.file_type();
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_symlink() {
                let target = fs::read_link(&path)?;
                let parent = path.parent().unwrap_or(root);
                if !spend_link_check_steps(&mut steps, parent.components().count()) {
                    return Err(over_budget());
                }
                let base = parent.canonicalize()?;
                match link_target_stays_within(&real_root, root, &base, &target, &mut steps) {
                    LinkCheck::Inside => {}
                    LinkCheck::Outside => bail!(
                        "symlink {} points outside of {}: {}",
                        display_path(&path),
                        display_path(root),
                        target.display()
                    ),
                    LinkCheck::TooManyLinks => bail!(
                        "symlink {} in {} resolves through more than 40 links: {}",
                        display_path(&path),
                        display_path(root),
                        target.display()
                    ),
                    LinkCheck::OverBudget => return Err(over_budget()),
                }
            }
        }
    }
    Ok(())
}

fn link_check_over_budget(root: &Path) -> jdx_err::Report {
    jdx_err::err!(
        "the symlinks in {} take too long to check (more than {LINK_CHECK_STEPS} steps), so the archive is refused",
        display_path(root)
    )
}

/// Takes `n` steps from the budget of [`ensure_symlinks_stay_within`], and
/// reports whether there were enough.
fn spend_link_check_steps(steps: &mut u64, n: usize) -> bool {
    match steps.checked_sub(n as u64) {
        Some(left) => {
            *steps = left;
            true
        }
        None => {
            *steps = 0;
            false
        }
    }
}

/// Rewrites absolute symlinks whose target exists inside `root` (as `root` plus
/// the target) to relative links, so an archive that links `usr/bin/tool` to
/// `/opt/pkg/bin/tool` installs with a link into its own tree. Links to paths
/// that are not in the tree, contain `..`, or would still leave `root` once
/// rewritten are left untouched for [`ensure_symlinks_stay_within`] to refuse.
#[cfg(unix)]
fn rebase_absolute_symlinks_into_tree(root: &Path, steps: &mut u64) -> Result<()> {
    let real_root = root.canonicalize()?;
    let over_budget = || link_check_over_budget(root);
    // A link can depend on another absolute link that is rewritten later in the
    // walk, so repeat until a pass rewrites nothing. Each rewrite turns an
    // absolute link relative, so this ends, and every pass is charged to the
    // budget.
    loop {
        let mut rewrote = false;
        let mut dirs = vec![root.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(&dir)? {
                let path = entry?.path();
                if !spend_link_check_steps(steps, 1) {
                    return Err(over_budget());
                }
                let kind = fs::symlink_metadata(&path)?.file_type();
                if kind.is_dir() {
                    dirs.push(path);
                    continue;
                }
                if !kind.is_symlink() {
                    continue;
                }
                let target = fs::read_link(&path)?;
                let Ok(inner) = target.strip_prefix("/") else {
                    continue;
                };
                let Some(inner) = inner.to_str().filter(|inner| is_safe_relative_path(inner))
                else {
                    continue;
                };
                let candidate = root.join(inner);
                if fs::symlink_metadata(&candidate).is_err() {
                    continue;
                }
                let parent = path.parent().unwrap_or(root);
                let replacement = relative_path(parent, &candidate);
                if !spend_link_check_steps(steps, parent.components().count()) {
                    return Err(over_budget());
                }
                let base = parent.canonicalize()?;
                match link_target_stays_within(&real_root, root, &base, &replacement, steps) {
                    LinkCheck::Inside => {
                        make_symlink(&replacement, &path)?;
                        rewrote = true;
                    }
                    LinkCheck::Outside | LinkCheck::TooManyLinks => {}
                    LinkCheck::OverBudget => return Err(over_budget()),
                }
            }
        }
        if !rewrote {
            return Ok(());
        }
    }
}

/// Rewrites absolute symlinks in a guest root filesystem to relative links.
///
/// A guest root filesystem is later mounted as `/`, so `/bin/tool` in it
/// means `<root>/bin/tool`, not the host's `/bin/tool`. Rebase those links
/// before checking the enclosing archive with [`ensure_symlinks_stay_within`]
/// so the installed tree never contains a link that resolves outside it.
#[cfg(unix)]
pub fn rebase_guest_rootfs_absolute_symlinks(root: &Path) -> Result<()> {
    if fs::symlink_metadata(root)?.file_type().is_symlink() {
        bail!("{} is a symlink", display_path(root));
    }
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let kind = fs::symlink_metadata(&path)?.file_type();
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_symlink() {
                let target = fs::read_link(&path)?;
                if target.is_absolute() {
                    let replacement = if target == Path::new("/") {
                        relative_path(path.parent().unwrap(), root)
                    } else {
                        let target = target.strip_prefix(Path::new("/")).unwrap();
                        let target = target.to_str().ok_or_else(|| {
                            jdx_err::err!(
                                "absolute symlink target is not valid UTF-8: {}",
                                path.display()
                            )
                        })?;
                        if !is_safe_relative_path(target) {
                            bail!(
                                "absolute symlink target escapes guest rootfs: {} -> /{}",
                                display_path(&path),
                                target
                            );
                        }
                        relative_path(path.parent().unwrap(), &root.join(target))
                    };
                    make_symlink(&replacement, &path)?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn relative_path(from: &Path, to: &Path) -> PathBuf {
    use std::path::Component;

    let from = from.components().collect::<Vec<_>>();
    let to = to.components().collect::<Vec<_>>();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut relative = PathBuf::new();
    for component in &from[common..] {
        if matches!(component, Component::Normal(_)) {
            relative.push("..");
        }
    }
    for component in &to[common..] {
        relative.push(component.as_os_str());
    }
    if relative.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        relative
    }
}

/// The outcome of [`link_target_stays_within`].
enum LinkCheck {
    Inside,
    Outside,
    /// Resolving the target follows more than 40 different links.
    TooManyLinks,
    /// The step budget of [`ensure_symlinks_stay_within`] ran out.
    OverBudget,
}

/// Resolves `target` as seen from the directory `base` (already real), following
/// every link on the way, and reports whether each step stays under `root` (the
/// real path of the tree, which is `given_root` as the caller spelled it).
/// Components that do not exist are taken as written.
///
/// A link met again with the same rest of the path still to walk is a loop: the
/// walk would repeat forever, and the kernel refuses such a path. Its name is
/// then taken as written and the rest of the path is still checked, because
/// resolvers that look up one component at a time end up there. `target` is
/// the target of a link, which counts as the first link followed: more than 40
/// different links in all is [`LinkCheck::TooManyLinks`], as the kernel refuses
/// to open a path that follows more than 40. The work is charged to `steps`.
fn link_target_stays_within(
    root: &Path,
    given_root: &Path,
    base: &Path,
    target: &Path,
    steps: &mut u64,
) -> LinkCheck {
    use std::collections::VecDeque;
    use std::path::Component;
    const MAX_LINKS: usize = 40;
    let parts = |path: &Path| -> VecDeque<PathBuf> {
        path.components()
            .map(|part| PathBuf::from(part.as_os_str()))
            .collect()
    };
    let mut current = base.to_path_buf();
    let mut pending = parts(target);
    if !spend_link_check_steps(steps, pending.len()) {
        return LinkCheck::OverBudget;
    }
    // Each link followed, with what was left to walk after it.
    let mut followed: Vec<(PathBuf, VecDeque<PathBuf>)> = vec![];
    while let Some(part) = pending.pop_front() {
        if !spend_link_check_steps(steps, 1) {
            return LinkCheck::OverBudget;
        }
        let Some(component) = part.components().next() else {
            continue;
        };
        match component {
            Component::Prefix(_) | Component::RootDir => {
                // An absolute path stays inside only if it names the tree's
                // root, by either spelling; walk the rest from the root rather
                // than through the root's ancestors.
                let absolute: PathBuf = std::iter::once(part).chain(pending.drain(..)).collect();
                let Some(rest) = [root, given_root]
                    .into_iter()
                    .find_map(|root| absolute.strip_prefix(root).ok())
                else {
                    return LinkCheck::Outside;
                };
                pending = parts(rest);
                if !spend_link_check_steps(steps, pending.len()) {
                    return LinkCheck::OverBudget;
                }
                current = root.to_path_buf();
            }
            Component::CurDir => {}
            Component::ParentDir => {
                current.pop();
            }
            Component::Normal(name) => {
                let candidate = current.join(name);
                // The lookup walks every component of the path.
                if !spend_link_check_steps(steps, candidate.components().count()) {
                    return LinkCheck::OverBudget;
                }
                match fs::read_link(&candidate) {
                    Ok(link) => {
                        // Comparing against the links followed so far.
                        if !spend_link_check_steps(steps, (followed.len() + 1) * pending.len()) {
                            return LinkCheck::OverBudget;
                        }
                        if followed
                            .iter()
                            .any(|(seen, rest)| *seen == candidate && *rest == pending)
                        {
                            current = candidate;
                        } else if followed.len() + 1 == MAX_LINKS {
                            return LinkCheck::TooManyLinks;
                        } else {
                            let link_parts = link.components().count();
                            if !spend_link_check_steps(steps, pending.len() + link_parts) {
                                return LinkCheck::OverBudget;
                            }
                            followed.push((candidate, pending.clone()));
                            for part in link.components().rev() {
                                pending.push_front(PathBuf::from(part.as_os_str()));
                            }
                        }
                    }
                    Err(_) => current = candidate,
                }
            }
        }
        if !current.starts_with(root) {
            return LinkCheck::Outside;
        }
    }
    LinkCheck::Inside
}

fn sanitize_7z_entry_path(path: &str) -> Result<PathBuf> {
    let normalized = PathBuf::from(path.replace('\\', "/"));
    let mut safe_path = PathBuf::new();

    for component in normalized.components() {
        match component {
            std::path::Component::Normal(part) => safe_path.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                bail!("7z archive entry path escapes extraction directory: {path}")
            }
        }
    }

    Ok(safe_path)
}

pub fn split_file_name(path: &Path) -> (String, String) {
    let file_name = path.file_name().unwrap().to_string_lossy();
    let (file_name_base, ext) = file_name
        .split_once('.')
        .unwrap_or((file_name.as_ref(), ""));
    (file_name_base.to_string(), ext.to_string())
}

pub fn same_file(a: &Path, b: &Path) -> bool {
    a == b || desymlink_path(a) == desymlink_path(b)
}

/// Whether `path`, as written, is `dir` or a path below it. `Path::starts_with`
/// alone compares components, so it also accepts `dir/../elsewhere`: a `..`
/// behind the prefix can lead anywhere, and such a path is not within `dir`.
pub fn path_stays_within(path: &Path, dir: &Path) -> bool {
    path.strip_prefix(dir).is_ok_and(|rest| {
        !rest
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    })
}

/// Returns whether `path` starts with `prefix` either lexically or after
/// resolving symlinks and the existing path prefix. A path with a `..` behind
/// the prefix is only compared resolved, see [`path_stays_within`]. Resolving
/// stops at the first component that does not exist and keeps the rest as
/// written, so a `..` left there is not within `prefix` either: Windows, for
/// one, resolves `missing\..` without looking for `missing`.
pub fn path_starts_with_resolved(path: &Path, prefix: &Path) -> bool {
    path_stays_within(path, prefix)
        || path_stays_within(&desymlink_path(path), &desymlink_path(prefix))
}

fn resolve_path_with_existing_prefix(path: &Path) -> PathBuf {
    let mut resolved = if path.is_relative() {
        env::current_dir().unwrap_or_default()
    } else {
        PathBuf::new()
    };
    let mut components = path.components();
    while let Some(component) = components.next() {
        if matches!(component, std::path::Component::CurDir) {
            continue;
        }
        #[cfg(windows)]
        if matches!(
            component,
            std::path::Component::Prefix(_) | std::path::Component::RootDir
        ) {
            // A drive prefix such as `C:` is drive-relative until its root is
            // present, so do not canonicalize the two components separately.
            resolved.push(component.as_os_str());
            continue;
        }
        let candidate = resolved.join(component.as_os_str());
        match candidate.canonicalize() {
            Ok(candidate) => resolved = candidate,
            Err(_) => {
                #[cfg(windows)]
                {
                    // PathBuf::push lexically resolves `..` after a verbatim
                    // (`\\?\`) prefix, but the unresolved suffix must remain
                    // opaque so two potentially different files stay distinct.
                    let mut raw = resolved.into_os_string();
                    if Path::new(&raw).file_name().is_some() {
                        raw.push("\\");
                    }
                    raw.push(component.as_os_str());
                    for component in components {
                        raw.push("\\");
                        raw.push(component.as_os_str());
                    }
                    resolved = raw.into();
                }
                #[cfg(not(windows))]
                {
                    resolved.push(component.as_os_str());
                    resolved.extend(components.map(|component| component.as_os_str()));
                }
                break;
            }
        }
    }
    resolved
}

pub fn desymlink_path(p: &Path) -> PathBuf {
    if p.is_symlink()
        && let Ok(target) = fs::read_link(p)
    {
        let target = if target.is_absolute() {
            target
        } else {
            p.parent().unwrap_or_else(|| Path::new("")).join(target)
        };
        return target
            .canonicalize()
            .unwrap_or_else(|_| resolve_path_with_existing_prefix(&target));
    }
    p.canonicalize()
        .unwrap_or_else(|_| resolve_path_with_existing_prefix(p))
}

/// Resolutions made by [`desymlink_path_cached`], and how many times
/// [`clear_desymlink_cache`] has run. A lookup caches its result only if no
/// clear happened while it was resolving, so a resolution made before a clear
/// cannot be stored after it.
static DESYMLINKED: Lazy<Mutex<(u64, HashMap<PathBuf, PathBuf>)>> = Lazy::new(Default::default);

/// [`desymlink_path`] with resolutions of existing absolute paths cached until
/// [`clear_desymlink_cache`]. A path that does not exist yet is resolved on
/// every call, since it may be created later in the process.
pub fn desymlink_path_cached(p: &Path) -> PathBuf {
    if !p.is_absolute() {
        return desymlink_path(p);
    }
    let generation = {
        let cache = DESYMLINKED.lock().unwrap();
        if let Some(resolved) = cache.1.get(p) {
            return resolved.clone();
        }
        cache.0
    };
    let resolved = desymlink_path(p);
    if p.exists() {
        let mut cache = DESYMLINKED.lock().unwrap();
        if cache.0 == generation {
            cache.1.insert(p.to_path_buf(), resolved.clone());
        }
    }
    resolved
}

/// Forget every resolution [`desymlink_path_cached`] has made, so the next call
/// follows symlinks as they are now. Config reloads call this: a symlink
/// retargeted since the last load must not keep its old destination.
pub fn clear_desymlink_cache() {
    let mut cache = DESYMLINKED.lock().unwrap();
    cache.0 += 1;
    cache.1.clear();
}

pub fn clone_dir(from: &PathBuf, to: &PathBuf) -> Result<()> {
    if cfg!(target_os = "macos") {
        cmd!("/bin/cp", "-cR", from, to).run()?;
    } else if cfg!(windows) {
        // robocopy exits 0-7 when the copy succeeded (1 means files were copied) and 8 or
        // more on failure, so a nonzero exit is not an error by itself. Only 0-7 is success.
        let output = cmd!("robocopy", from, to, "/MIR").unchecked().run()?;
        // A negative code is a crash such as an access violation, not a copy result.
        if !matches!(output.status.code(), Some(0..=7)) {
            jdx_err::bail!("robocopy failed with {}", output.status);
        }
    } else {
        cmd!("cp", "--reflink=auto", "-r", from, to).run()?;
    }
    Ok(())
}

/// Skips leading CurDir (".") components from a path's components iterator.
/// Archives often have paths like "./foo/bar" where the leading "." should be ignored.
fn skip_curdir_components(path: &Path) -> impl Iterator<Item = std::path::Component<'_>> {
    path.components()
        .skip_while(|c| matches!(c, std::path::Component::CurDir))
}

/// The top-level directory or file that the first entry of a tar archive unpacks to, skipping
/// leading `.` components. Reads only as far as that entry, so a large archive is not
/// decompressed in full. `None` for an archive with no such entry.
pub fn first_tar_entry_top_level(
    archive: &Path,
    format: ExtractionFormat,
) -> Result<Option<String>> {
    let tar = open_tar(format, archive)?;
    let mut archive = Archive::new(tar);
    for entry in archive.entries()? {
        let entry = entry?;
        let path = entry.path()?;
        if let Some(first) = skip_curdir_components(&path).next() {
            return Ok(Some(first.as_os_str().to_string_lossy().to_string()));
        }
    }
    Ok(None)
}

/// Inspects the top-level contents of a tar archive without extracting it.
///
/// Stops at the second distinct top-level entry, which already settles
/// [`should_strip_components`]. A tar entry name can be up to 1 MiB and
/// compresses to a few bytes, so collecting every name would let a tiny
/// archive hold gigabytes of memory.
pub fn inspect_tar_contents(
    archive: &Path,
    format: ExtractionFormat,
) -> Result<Vec<(String, bool)>> {
    let tar = open_tar(format, archive)?;
    let mut archive = Archive::new(tar);
    let mut top_level_components = std::collections::HashMap::new();

    for entry in archive.entries()? {
        let entry = entry?;
        let path = entry.path()?;
        let entry_type = entry.entry_type();

        // Get the first non-CurDir component of the path (top-level directory/file)
        let mut components = skip_curdir_components(&path);

        if let Some(first_component) = components.next() {
            let name = first_component.as_os_str().to_string_lossy().to_string();

            // Check if this entry indicates the component is a directory
            // It's a directory if the entry type is dir OR if there are more components after the first
            let is_directory = entry_type == EntryType::Directory || components.next().is_some();

            // Update the component's directory status
            // A component is a directory if ANY entry indicates it's a directory
            let existing = top_level_components.entry(name).or_insert(false);
            *existing = *existing || is_directory;
            if top_level_components.len() > 1 {
                break;
            }
        }
    }

    Ok(top_level_components.into_iter().collect())
}

/// Inspects the top-level contents of a zip archive without extracting it.
///
/// Like [`inspect_tar_contents`], stops at the second distinct top-level entry.
pub fn inspect_zip_contents(archive: &Path) -> Result<Vec<(String, bool)>> {
    let f = File::open(archive)?;
    let mut archive = ZipArchive::new(f)
        .wrap_err_with(|| format!("failed to open zip archive: {}", display_path(archive)))?;
    let mut top_level_components = std::collections::HashMap::new();

    for i in 0..archive.len() {
        let file = archive.by_index(i)?;
        if let Some(path) = file.enclosed_name() {
            // Get the first non-CurDir component of the path (top-level directory/file)
            let mut components = skip_curdir_components(&path);

            if let Some(first_component) = components.next() {
                let name = first_component.as_os_str().to_string_lossy().to_string();

                // Check if this entry indicates the component is a directory
                // It's a directory if the entry type is dir OR if there are more components after the first
                let is_directory = file.is_dir() || components.next().is_some();

                let existing = top_level_components.entry(name).or_insert(false);
                *existing = *existing || is_directory;
                if top_level_components.len() > 1 {
                    break;
                }
            }
        }
    }

    Ok(top_level_components.into_iter().collect())
}

/// Adapted from inspect_tar_contents for 7z archives, and like it stops at the
/// second distinct top-level entry.
pub fn inspect_7z_contents(archive: &Path) -> Result<Vec<(String, bool)>> {
    ensure_7z_header_within_limit(archive)?;
    let sevenz = sevenz_rust2::Archive::open(archive)?;
    let mut top_level_components = std::collections::HashMap::new();

    for file in &sevenz.files {
        let path = sanitize_7z_entry_path(file.name())?;

        // Get the first non-CurDir component of the path (top-level directory/file)
        let mut components = skip_curdir_components(&path);

        if let Some(first_component) = components.next() {
            let name = first_component.as_os_str().to_string_lossy().to_string();
            // It's a directory if the entry type is dir OR if there are more components after the first
            let is_directory = file.is_directory() || components.next().is_some();

            let existing = top_level_components.entry(name).or_insert(false);
            *existing = *existing || is_directory;
            if top_level_components.len() > 1 {
                break;
            }
        }
    }

    Ok(top_level_components.into_iter().collect())
}

/// Determines if strip_components=1 should be applied based on archive structure
pub fn should_strip_components(archive: &Path, format: ExtractionFormat) -> Result<bool> {
    let top_level_entries = match format {
        // A lone directory here is an `.app` bundle or a package component,
        // which keeps its name.
        ExtractionFormat::Dmg | ExtractionFormat::Pkg => return Ok(false),
        ExtractionFormat::Zip => inspect_zip_contents(archive)?,
        ExtractionFormat::SevenZip => inspect_7z_contents(archive)?,
        ExtractionFormat::Msi => msi_package::inspect_msi_contents(archive)?,
        _ => inspect_tar_contents(archive, format)?,
    };

    // If there's exactly one top-level entry and it's a directory, we should strip it
    if top_level_entries.len() == 1 {
        let (_, is_directory) = &top_level_entries[0];
        Ok(*is_directory)
    } else {
        Ok(false)
    }
}

#[derive(Debug, Clone)]
pub struct ArchiveContent {
    pub name: String,
    pub sha256: String,
}

/// How many bytes [`archive_content_files`] hashes per byte of archive before it
/// gives up.
///
/// Nothing has vouched for the archive yet, and hashing writes nothing, so no
/// full disk ends it. Zip entries that share one member, sparse tar members and
/// plain decompression bombs would otherwise turn a few kilobytes of download
/// into hours of hashing, or no end at all.
const ARCHIVE_CONTENT_MAX_RATIO: u64 = 100;
/// An archive may always unpack to this much, whatever its ratio.
const ARCHIVE_CONTENT_MIN_BUDGET: u64 = 256 * 1024 * 1024;

/// Return the regular files in an archive after applying strip-components.
///
/// This is intentionally stricter than extraction: content-level provenance is
/// only safe when every installed regular file is covered, so ambiguous archive
/// entries (links, unsafe paths, stripped-away file names, unsupported formats)
/// fail closed instead of being ignored.
pub fn archive_content_files(
    archive_path: &Path,
    format: ExtractionFormat,
    strip_components: usize,
) -> Result<Vec<ArchiveContent>> {
    if strip_components > 1 {
        bail!("content-level SLSA verification only supports strip_components values of 0 or 1");
    }
    let budget = fs::metadata(archive_path)?
        .len()
        .saturating_mul(ARCHIVE_CONTENT_MAX_RATIO)
        .max(ARCHIVE_CONTENT_MIN_BUDGET);

    match format {
        ExtractionFormat::TarGz
        | ExtractionFormat::TarXz
        | ExtractionFormat::TarBz2
        | ExtractionFormat::TarZst
        | ExtractionFormat::Tar
        | ExtractionFormat::TarBr
        | ExtractionFormat::TarLz4
        | ExtractionFormat::TarSz => {
            archive_content_files_tar(archive_path, format, strip_components, budget)
        }
        ExtractionFormat::Zip => archive_content_files_zip(archive_path, strip_components, budget),
        ExtractionFormat::SevenZip => {
            bail!("content-level SLSA verification does not support 7z archives")
        }
        ExtractionFormat::Msi => {
            bail!("content-level SLSA verification does not support msi packages")
        }
        ExtractionFormat::Dmg | ExtractionFormat::Pkg => {
            bail!("content-level SLSA verification does not support .{format} files")
        }
        ExtractionFormat::Gz
        | ExtractionFormat::Xz
        | ExtractionFormat::Bz2
        | ExtractionFormat::Zst
        | ExtractionFormat::Br
        | ExtractionFormat::Lz4
        | ExtractionFormat::Sz
        | ExtractionFormat::Raw => {
            bail!("content-level SLSA verification only supports archive formats")
        }
        ExtractionFormat::Rar => bail!("rar format not supported"),
    }
}

fn archive_content_files_tar(
    archive_path: &Path,
    format: ExtractionFormat,
    strip_components: usize,
    mut budget: u64,
) -> Result<Vec<ArchiveContent>> {
    let tar = open_tar(format, archive_path)?;
    let mut archive = Archive::new(tar);
    let mut files = Vec::new();

    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let entry_type = entry.entry_type();
        if entry_type == EntryType::Directory {
            continue;
        }
        if entry_type != EntryType::File {
            bail!(
                "content-level SLSA verification does not support non-regular archive entry: {}",
                path.display()
            );
        }
        let name = normalize_archive_content_path(&path, strip_components)?;
        // For a sparse member this is the size including its holes, which
        // jdx-tar reads back as zeroes.
        let size = entry.size();
        let sha256 = sha256_reader(&mut entry, size, &mut budget)?;
        files.push(ArchiveContent { name, sha256 });
    }

    validate_archive_content_files(files)
}

fn archive_content_files_zip(
    archive_path: &Path,
    strip_components: usize,
    mut budget: u64,
) -> Result<Vec<ArchiveContent>> {
    let f = File::open(archive_path)?;
    let mut archive = ZipArchive::new(f)
        .wrap_err_with(|| format!("failed to open zip archive: {}", display_path(archive_path)))?;
    let mut files = Vec::new();

    for i in 0..archive.len() {
        let mut file = archive.by_index(i)?;
        // `is_dir` only looks at the name and `is_symlink` only at the mode, so one
        // entry can be both. `ZipArchive::extract` creates such an entry as a symlink,
        // so ask in the same order.
        if file.is_symlink() {
            bail!(
                "content-level SLSA verification does not support symlink archive entry: {}",
                file.name().as_deref().unwrap_or("<unreadable name>")
            );
        }
        if file.is_dir() {
            continue;
        }
        let enclosed_name = file.enclosed_name().ok_or_else(|| {
            jdx_err::err!(
                "content-level SLSA verification rejected unsafe zip path: {}",
                file.name().as_deref().unwrap_or("<unreadable name>")
            )
        })?;
        let name = normalize_archive_content_path(&enclosed_name, strip_components)?;
        let size = file.size();
        let sha256 = sha256_reader(&mut file, size, &mut budget)?;
        files.push(ArchiveContent { name, sha256 });
    }

    validate_archive_content_files(files)
}

/// Hash an archive entry and deduct what was read from `budget`.
///
/// The declared `size` refuses an oversized entry before any work is done. What
/// is deducted is what was read, because a zip entry can inflate to more than it
/// declares.
fn sha256_reader(reader: &mut impl Read, size: u64, budget: &mut u64) -> Result<String> {
    let over_budget = || {
        jdx_err::err!(
            "content-level SLSA verification rejected an archive that unpacks to more than {ARCHIVE_CONTENT_MAX_RATIO} times its size"
        )
    };
    if size > *budget {
        return Err(over_budget());
    }
    let mut hasher = Sha256::new();
    let mut buf = [0; 8192];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        *budget = budget.checked_sub(n as u64).ok_or_else(over_budget)?;
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn validate_archive_content_files(files: Vec<ArchiveContent>) -> Result<Vec<ArchiveContent>> {
    if files.is_empty() {
        bail!("content-level SLSA verification found no regular files in archive");
    }
    let mut names = std::collections::HashSet::new();
    for file in &files {
        if !names.insert(file.name.clone()) {
            bail!(
                "content-level SLSA verification found duplicate installed archive path: {}",
                file.name
            );
        }
    }
    Ok(files)
}

fn normalize_archive_content_path(path: &Path, strip_components: usize) -> Result<String> {
    let mut parts = Vec::new();
    for component in skip_curdir_components(path) {
        match component {
            std::path::Component::Normal(part) => parts.push(part.to_string_lossy().to_string()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                bail!(
                    "content-level SLSA verification rejected unsafe archive path: {}",
                    path.display()
                )
            }
        }
    }
    if strip_components > parts.len() {
        bail!(
            "content-level SLSA verification stripped all components from archive path: {}",
            path.display()
        );
    }
    let parts = &parts[strip_components..];
    if parts.is_empty() {
        bail!(
            "content-level SLSA verification stripped all components from archive path: {}",
            path.display()
        );
    }
    Ok(parts.join("/"))
}

mod cab;
mod msi_package;

#[cfg(test)]
mod tests;
