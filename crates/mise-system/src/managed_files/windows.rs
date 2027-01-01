//! How `[bootstrap.files]` and `[bootstrap.directories]` read and change paths on Windows.
//!
//! There is no helper that elevates: a run changes what its user may change, and an elevated run
//! everything. An elevated run must not be redirected by a link that another account planted in
//! a directory it can write, such as `C:\ProgramData`, so it reaches every path through a
//! [`Parent`].

use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};

use jdx_err::{Result, WrapErr, bail, err};
use mise_config::managed_files::Acl;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_HIDDEN, FILE_CASE_SENSITIVE_INFO, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_DELETE_ON_CLOSE,
    FILE_RENAME_INFO, FILE_SHARE_READ, FILE_SHARE_WRITE, FileCaseSensitiveInfo,
    FileDispositionInfo, FileDispositionInfoEx, FileRenameInfo, FileRenameInfoEx,
    GetFileInformationByHandleEx, GetFinalPathNameByHandleW, SetFileInformationByHandle,
};

use super::{
    BlockEdit, ManagedPathKind, PathInspection, PrivilegedAction, PrivilegedPathInspection,
    content_matches_declared, is_permission_denied, validate_privileged_target,
};
use crate::windows_security::{
    BackupPrivileges, DELETE, DesiredSecurity, ELEVATION_HINT, ExpectedSecurity, FileSecurity,
    READ_CONTROL, SHARE_ALL, Sid, WRITE_DAC, WRITE_OWNER, check, create_ordinary_file,
    create_private_directory, create_private_file, is_elevated, link_is_untrusted, may_open,
    open_no_follow, resolve, set_security, verbatim,
};

/// `FILE_READ_DATA` on a file, `FILE_LIST_DIRECTORY` on a directory.
const READ_DATA: u32 = 0x1;
/// `FILE_WRITE_DATA` on a file, `FILE_ADD_FILE` on a directory.
const WRITE_DATA: u32 = 0x2;
/// `FILE_ADD_SUBDIRECTORY`
const ADD_SUBDIRECTORY: u32 = 0x4;
/// `FILE_DELETE_CHILD`
const DELETE_CHILD: u32 = 0x40;
const READ_ATTRIBUTES: u32 = 0x80;
const SYNCHRONIZE: u32 = 0x0010_0000;

const FILE_CS_FLAG_CASE_SENSITIVE_DIR: u32 = 0x1;

const FILE_RENAME_FLAG_REPLACE_IF_EXISTS: u32 = 0x1;
const FILE_RENAME_FLAG_POSIX_SEMANTICS: u32 = 0x2;
const FILE_RENAME_FLAG_IGNORE_READONLY_ATTRIBUTE: u32 = 0x40;

/// Links followed on the way to one path before giving up on a loop.
const MAX_LINKS: usize = 40;

impl PrivilegedAction {
    pub(super) fn apply(&self) -> Result<()> {
        let _privileges = BackupPrivileges::enable();
        match self {
            Self::WriteFile {
                path,
                content,
                owner,
                acl,
                replace,
                ..
            } => write_file(
                &validate_privileged_target(path)?,
                content.as_bytes(),
                owner.as_deref(),
                acl.as_ref(),
                *replace,
            ),
            Self::EditBlock {
                path,
                block,
                body,
                owner,
                acl,
                ..
            } => edit_block(
                &validate_privileged_target(path)?,
                block,
                body,
                owner.as_deref(),
                acl.as_ref(),
            ),
            Self::RemoveFile { path } => remove_file(&validate_privileged_target(path)?),
            Self::SetFileMetadata {
                path, owner, acl, ..
            } => set_file_security(
                &validate_privileged_target(path)?,
                owner.as_deref(),
                acl.as_ref(),
            ),
            Self::CreateDirectory {
                path,
                owner,
                acl,
                replace,
                ..
            } => create_directory(
                &validate_privileged_target(path)?,
                owner.as_deref(),
                acl.as_ref(),
                *replace,
            ),
            Self::RemoveDirectory { path, recursive } => {
                remove_directory(&validate_privileged_target(path)?, *recursive)
            }
            Self::WriteSystemPreferences { domain, values } => {
                crate::defaults::write_system_preferences(domain, values)
            }
            Self::SetPower { settings } => crate::power::set(settings),
            Self::SetSpotlightIndexing { enabled } => crate::spotlight::set(*enabled),
            Self::SetHostname { hostname } => crate::host_settings::set_hostname(hostname),
            Self::SetTimezone { timezone } => crate::host_settings::set_timezone(timezone),
        }
    }
}

/// The path as this process first spelled it and each directory above it. Windows ignores case in
/// most directories and `Path` does not, so declared paths go through here before they are
/// compared. A name keeps its own spelling where case matters or mise cannot tell.
pub(super) fn one_spelling(path: &Path) -> PathBuf {
    use std::os::windows::ffi::OsStrExt;

    type Spellings = HashMap<(PathBuf, Vec<u16>), PathBuf>;
    static SPELLINGS: LazyLock<Mutex<Spellings>> = LazyLock::new(Mutex::default);

    // Windows maps each UTF-16 unit on its own too, so nothing changes its length.
    let upper = |unit: u16| {
        let mut upper = char::from_u32(unit.into())
            .into_iter()
            .flat_map(char::to_uppercase);
        match (upper.next(), upper.next()) {
            (Some(only), None) => u16::try_from(u32::from(only)).unwrap_or(unit),
            _ => unit,
        }
    };
    let _privileges = BackupPrivileges::enable();
    let mut case = NameCase::Ignored;
    let mut spelled = PathBuf::new();
    for component in path.components() {
        if matches!(component, Component::Normal(_)) && case != NameCase::Unreachable {
            case = name_case(&spelled, case);
        }
        let path = spelled.join(component);
        spelled = if case == NameCase::Ignored {
            let name = component.as_os_str().encode_wide().map(upper).collect();
            let mut spellings = SPELLINGS.lock().unwrap_or_else(PoisonError::into_inner);
            spellings.entry((spelled, name)).or_insert(path).clone()
        } else {
            path
        };
    }
    spelled
}

/// Whether names in a directory that differ only in case are the same name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NameCase {
    Ignored,
    Matters,
    /// Windows does not say, but may for a directory below.
    Unknown,
    /// An elevated run looks no further, since there is or may be an untrusted link.
    Unreachable,
}

/// The [`NameCase`] of `directory`, which will be that of the one above when it does not exist.
fn name_case(directory: &Path, above: NameCase) -> NameCase {
    let unknown = if is_elevated() {
        NameCase::Unreachable
    } else {
        NameCase::Unknown
    };
    let mut handle = match open_no_follow(directory, READ_ATTRIBUTES, SHARE_ALL) {
        Ok(handle) => handle,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return above,
        Err(_) => return unknown,
    };
    let Ok(metadata) = handle.metadata() else {
        return unknown;
    };
    if metadata.file_type().is_symlink() {
        let trusted = !is_elevated()
            || open_no_follow(directory, READ_CONTROL, SHARE_ALL)
                .and_then(|link| link_is_untrusted(&link))
                .is_ok_and(|untrusted| !untrusted);
        if !trusted {
            return NameCase::Unreachable;
        }
        let target = fs::OpenOptions::new()
            .access_mode(READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(directory);
        let Ok(target) = target else {
            return unknown;
        };
        handle = target;
    }
    let mut information = FILE_CASE_SENSITIVE_INFO { Flags: 0 };
    // SAFETY: the handle is open and the structure is the one this class fills
    let read = check(unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle(),
            FileCaseSensitiveInfo,
            (&raw mut information).cast(),
            size_of::<FILE_CASE_SENSITIVE_INFO>() as u32,
        )
    });
    match read {
        Ok(()) if information.Flags & FILE_CS_FLAG_CASE_SENSITIVE_DIR != 0 => NameCase::Matters,
        Ok(()) => NameCase::Ignored,
        // File systems without the attribute ignore case.
        Err(error) if is_unsupported(&error) => NameCase::Ignored,
        Err(_) => NameCase::Unknown,
    }
}

/// A link on the way to a path that an elevated run does not follow.
#[derive(Debug)]
struct UntrustedLink(PathBuf);

impl std::fmt::Display for UntrustedLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "refusing to follow link {}, which another account can change",
            self.0.display()
        )
    }
}

impl std::error::Error for UntrustedLink {}

/// The directories down to a path, opened one by one.
struct Walk {
    /// Without `FILE_SHARE_DELETE`, so none of them can be renamed or replaced while held. The
    /// last one is `directory`.
    held: Vec<File>,
    /// The deepest directory that exists, with links resolved.
    directory: PathBuf,
    /// What does not exist below it.
    missing: VecDeque<OsString>,
}

/// Open each directory down to `path`, following a link only when no other account can have
/// made or changed it.
fn walk(path: &Path) -> Result<Walk> {
    let mut held = vec![];
    let mut links = 0;
    let (mut directory, mut missing) = split_root(path);
    held.push(hold(&directory)?);
    while let Some(name) = missing.front() {
        let next = directory.join(name);
        let Some(handle) = hold_in(held.last().expect("the root is held"), &next)? else {
            break;
        };
        missing.pop_front();
        let file_type = handle.metadata()?.file_type();
        if file_type.is_symlink() {
            if link_is_untrusted(&handle)? {
                return Err(UntrustedLink(next).into());
            }
            links += 1;
            if links > MAX_LINKS {
                bail!("too many links on the way to {}", path.display());
            }
            let target = std::path::absolute(directory.join(fs::read_link(&next)?))?;
            let (root, mut rest) = split_root(&target);
            rest.append(&mut missing);
            missing = rest;
            held.push(handle);
            held.push(hold(&root)?);
            directory = root;
        } else if file_type.is_dir() {
            directory = next;
            held.push(handle);
        } else {
            return Err(io::Error::from(io::ErrorKind::NotADirectory))
                .wrap_err_with(|| format!("failed to open directory {}", next.display()));
        }
    }
    Ok(Walk {
        held,
        directory,
        missing,
    })
}

/// Hold what `path` names in the held `directory`, or `None` when there is nothing. While it was
/// empty, `directory` could become a link, and `path` would then lead out of it. It is not empty
/// any more once this is held.
fn hold_in(directory: &File, path: &Path) -> Result<Option<File>> {
    let handle = match hold(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        handle => {
            handle.wrap_err_with(|| format!("failed to open directory {}", path.display()))?
        }
    };
    if !is_in(&handle, directory)? {
        let link = path.parent().unwrap_or(path);
        return Err(UntrustedLink(link.to_path_buf()).into());
    }
    Ok(Some(handle))
}

fn hold(directory: &Path) -> io::Result<File> {
    open_no_follow(
        directory,
        // Windows compares the share modes only of handles that can read, write or delete.
        READ_DATA | READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
    )
}

fn split_root(path: &Path) -> (PathBuf, VecDeque<OsString>) {
    let mut root = PathBuf::new();
    let mut names = VecDeque::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => root.push(component),
            component => names.push_back(component.as_os_str().to_os_string()),
        }
    }
    (root, names)
}

/// The directory a change happens in. For an elevated run, nobody can move it or put a link in
/// its place until this is dropped: the directories down to it are held open, and it holds a
/// file, since only an empty directory can be turned into a link.
struct Parent {
    directory: PathBuf,
    _held: Vec<File>,
    _anchor: Option<File>,
}

impl Parent {
    /// The parent of `path`, which must exist, and the path's name in it.
    fn of(path: &Path) -> Result<(Self, &OsStr)> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            bail!("managed file has no parent: {}", path.display());
        };
        Ok((Self::open(parent)?, name))
    }

    fn open(directory: &Path) -> Result<Self> {
        if !is_elevated() {
            return Ok(Self {
                directory: directory.to_path_buf(),
                _held: vec![],
                _anchor: None,
            });
        }
        let walk = walk(directory)?;
        if !walk.missing.is_empty() {
            return Err(io::Error::from(io::ErrorKind::NotFound))
                .wrap_err_with(|| format!("directory does not exist: {}", directory.display()));
        }
        Self::anchored(walk)
    }

    fn anchored(walk: Walk) -> Result<Self> {
        let anchor = create_private_file(
            &walk.directory.join(temporary_name()),
            DELETE | READ_ATTRIBUTES,
            0,
            FILE_ATTRIBUTE_HIDDEN | FILE_FLAG_DELETE_ON_CLOSE,
        )
        .wrap_err_with(|| format!("failed to write in {}", walk.directory.display()))?;
        // The directory was still empty and could become a link until the anchor existed.
        let held = walk.held.last().expect("a walk opens the root");
        if !is_in(&anchor, held)? {
            return Err(UntrustedLink(walk.directory).into());
        }
        Ok(Self {
            directory: walk.directory,
            _held: walk.held,
            _anchor: Some(anchor),
        })
    }

    /// Create `directory` and what is missing above it, as `mkdir -p` does.
    fn create(directory: &Path) -> Result<()> {
        if !is_elevated() {
            return fs::create_dir_all(directory).map_err(Into::into);
        }
        loop {
            let walk = walk(directory)?;
            let Some(next) = walk.missing.front().cloned() else {
                return Ok(());
            };
            let parent = Self::anchored(walk)?;
            match fs::create_dir(parent.directory.join(next)) {
                Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                    return Err(error.into());
                }
                _ => {}
            }
        }
    }
}

fn temporary_name() -> String {
    format!(".mise-{:016x}.tmp", rand::random::<u64>())
}

/// Whether the entry behind `child` really is in the directory behind `directory`.
fn is_in(child: &File, directory: &File) -> io::Result<bool> {
    Ok(final_path(child)?.parent() == Some(final_path(directory)?.as_path()))
}

/// Where the file behind a handle really is.
fn final_path(file: &File) -> io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;

    let mut buffer = vec![0u16; 512];
    loop {
        // SAFETY: the handle is open and the buffer has the length passed
        let length = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                0,
            )
        } as usize;
        match length {
            0 => return Err(io::Error::last_os_error()),
            length if length < buffer.len() => {
                return Ok(OsString::from_wide(&buffer[..length]).into());
            }
            length => buffer.resize(length + 1, 0),
        }
    }
}

/// What is at a path now.
struct Entry {
    file: File,
    kind: ManagedPathKind,
    security: FileSecurity,
}

impl Entry {
    /// Open the entry itself, not what it links to, or `None` when there is none.
    fn open(path: &Path, access: u32) -> io::Result<Option<Self>> {
        let access = access | READ_CONTROL | READ_ATTRIBUTES | SYNCHRONIZE;
        let file = match open_no_follow(path, access, SHARE_ALL) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Some(Self {
            kind: ManagedPathKind::from_metadata(&file.metadata()?),
            security: FileSecurity::read(&file)?,
            file,
        }))
    }

    fn read(&self) -> io::Result<Vec<u8>> {
        let mut content = vec![];
        (&self.file).read_to_end(&mut content)?;
        Ok(content)
    }

    /// Remove what the handle refers to: a file, a link of any type, or an empty directory.
    fn delete(self) -> io::Result<()> {
        delete(&self.file)
    }
}

/// Remove the file behind a handle opened with `DELETE`.
fn delete(file: &File) -> io::Result<()> {
    let information = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE
            | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
            | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    // SAFETY: the handle is open and the structure is the one this class takes
    let deleted = check(unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfoEx,
            (&raw const information).cast(),
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    });
    if !deleted.as_ref().is_err_and(is_unsupported) {
        return deleted;
    }
    let delete = 1u8;
    // SAFETY: as above; FILE_DISPOSITION_INFO is one BOOLEAN
    check(unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const delete).cast(),
            1,
        )
    })
}

/// Whether a file system lacks the newer way to rename and delete, as FAT does.
fn is_unsupported(error: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::{
        ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
    };

    error.raw_os_error().is_some_and(|code| {
        [
            ERROR_INVALID_FUNCTION,
            ERROR_INVALID_PARAMETER,
            ERROR_NOT_SUPPORTED,
        ]
        .contains(&(code as u32))
    })
}

/// A file being prepared next to its target, removed unless it is renamed over it.
struct TemporaryFile {
    file: File,
    renamed: bool,
}

impl TemporaryFile {
    /// Only its owner can open it if it is to get another access list.
    fn create(parent: &Path, security: &DesiredSecurity) -> io::Result<Self> {
        let access = WRITE_DATA
            | READ_ATTRIBUTES
            | READ_CONTROL
            | DELETE
            | WRITE_DAC
            | SYNCHRONIZE
            | security.owner.as_ref().map_or(0, |_| WRITE_OWNER);
        let path = parent.join(temporary_name());
        Ok(Self {
            file: match &security.access {
                Some(_) => create_private_file(&path, access, SHARE_ALL, 0)?,
                None => create_ordinary_file(&path, access, SHARE_ALL)?,
            },
            renamed: false,
        })
    }

    fn rename_over(mut self, target: &Path) -> io::Result<()> {
        let name = verbatim(target)?;
        let offset = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
        let size = offset + size_of_val(name.as_slice());
        // `u64` aligns the structure, whose last field is the start of the name.
        let mut buffer = vec![0u64; size.max(size_of::<FILE_RENAME_INFO>()).div_ceil(8)];
        let information = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        // SAFETY: the buffer is aligned and long enough for the structure and the name
        unsafe {
            (*information).FileNameLength = (size_of_val(name.as_slice()) - 2) as u32;
            information
                .byte_add(offset)
                .cast::<u16>()
                .copy_from_nonoverlapping(name.as_ptr(), name.len());
        }
        let rename = |class, flags: u32| {
            // SAFETY: as above, and the flags share their place with the older class's BOOLEAN,
            // whose TRUE is FILE_RENAME_FLAG_REPLACE_IF_EXISTS
            check(unsafe {
                (*information).Anonymous.Flags = flags;
                SetFileInformationByHandle(
                    self.file.as_raw_handle(),
                    class,
                    information.cast(),
                    size as u32,
                )
            })
        };
        let mut renamed = rename(
            FileRenameInfoEx,
            FILE_RENAME_FLAG_REPLACE_IF_EXISTS
                | FILE_RENAME_FLAG_POSIX_SEMANTICS
                | FILE_RENAME_FLAG_IGNORE_READONLY_ATTRIBUTE,
        );
        if renamed.as_ref().is_err_and(is_unsupported) {
            renamed = rename(FileRenameInfo, FILE_RENAME_FLAG_REPLACE_IF_EXISTS);
        }
        self.renamed = renamed.is_ok();
        renamed
    }
}

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        if !self.renamed
            && let Err(error) = delete(&self.file)
        {
            debug!("could not remove a temporary file: {error}");
        }
    }
}

fn write_file(
    path: &Path,
    content: &[u8],
    owner: Option<&str>,
    acl: Option<&Acl>,
    replace: bool,
) -> Result<()> {
    let security = resolve(owner, acl, false)?;
    let (parent, name) = open_file_parent(path)?;
    let target = parent.directory.join(name);
    let existing = open_existing(&target, 0)?;
    replace_file(&parent, &target, path, content, security, existing, replace)
}

fn open_file_parent(path: &Path) -> Result<(Parent, &OsStr)> {
    let parent = path
        .parent()
        .ok_or_else(|| err!("managed file has no parent: {}", path.display()))?;
    match fs::metadata(parent) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            bail!("managed file parent does not exist: {}", parent.display())
        }
        Ok(metadata) if !metadata.is_dir() => bail!(
            "managed file parent is not a directory: {}",
            parent.display()
        ),
        // What else is wrong shows when it is opened.
        _ => Parent::of(path),
    }
}

fn open_existing(path: &Path, access: u32) -> Result<Option<Entry>> {
    Entry::open(path, access).wrap_err_with(|| format!("failed to open {}", path.display()))
}

/// Put a complete new file in the place of `existing`. The content is written only after the new
/// file has its final access list, and nobody but its owner can open it before that.
fn replace_file(
    parent: &Parent,
    target: &Path,
    path: &Path,
    content: &[u8],
    mut security: DesiredSecurity,
    existing: Option<Entry>,
    replace: bool,
) -> Result<()> {
    let existing = match existing {
        Some(entry) if entry.kind == ManagedPathKind::File => {
            // What the entry does not declare stays as it is. Only an elevated run can give the
            // new file another owner; without one, it belongs to the user like any other, as on
            // Unix. A block edit has set the owner by now.
            if security.owner.is_none() && is_elevated() {
                security.owner = entry.security.owner().cloned();
            }
            security
                .access
                .get_or_insert_with(|| entry.security.access());
            None
        }
        Some(_) if !replace => bail!("refusing to replace non-file path: {}", path.display()),
        other => other,
    };
    let mut temporary = TemporaryFile::create(&parent.directory, &security)?;
    set_security(&temporary.file, &security)
        .wrap_err_with(|| format!("failed to set permissions on {}", path.display()))?;
    temporary.file.write_all(content)?;
    temporary.file.sync_all()?;
    if let Some(other) = existing {
        remove_other(target, other.kind)
            .wrap_err_with(|| format!("failed to replace {} with a file", path.display()))?;
    }
    temporary
        .rename_over(target)
        .wrap_err_with(|| format!("failed to atomically replace {}", path.display()))
}

/// Remove a path of another type than the one declared. A directory must be empty.
fn remove_other(target: &Path, kind: ManagedPathKind) -> Result<()> {
    let Some(entry) = Entry::open(target, DELETE)? else {
        return Ok(());
    };
    if entry.kind != kind {
        bail!("{} changed while it was being replaced", target.display());
    }
    entry.delete().map_err(Into::into)
}

fn edit_block(
    path: &Path,
    block: &BlockEdit,
    body: &str,
    owner: Option<&str>,
    acl: Option<&Acl>,
) -> Result<()> {
    let mut security = resolve(owner, acl, false)?;
    let (parent, name) = open_file_parent(path)?;
    let target = parent.directory.join(name);
    let existing = open_existing(&target, READ_DATA)?;
    if let Some(entry) = &existing
        && security.owner.is_none()
    {
        security.owner = foreign_owner(entry)?;
    }
    let text = match &existing {
        Some(entry) if entry.kind != ManagedPathKind::File => {
            bail!("refusing to edit non-file path {}", path.display())
        }
        Some(entry) => String::from_utf8(entry.read()?)
            .wrap_err_with(|| format!("{} is not valid UTF-8", path.display()))?,
        None => String::new(),
    };
    let updated = crate::edits::splice_block(
        &text,
        &block.comment,
        &block.id,
        body,
        &path.display().to_string(),
    )?;
    replace_file(
        &parent,
        &target,
        path,
        updated.as_bytes(),
        security,
        existing,
        false,
    )
}

/// The owner that replacing `entry` would change, which is any but this user. An edit keeps it,
/// so it takes administrator rights.
fn foreign_owner(entry: &Entry) -> Result<Option<Sid>> {
    let user = Sid::current_user()?;
    Ok(entry
        .security
        .owner()
        .filter(|owner| **owner != user)
        .cloned())
}

fn set_file_security(path: &Path, owner: Option<&str>, acl: Option<&Acl>) -> Result<()> {
    let mut security = resolve(owner, acl, false)?;
    let (parent, name) = Parent::of(path)?;
    let target = parent.directory.join(name);
    let left_out = leave_out_current_owner(&target, &mut security)?;
    let Some(entry) = open_existing(&target, security_access(&security))? else {
        bail!("{} does not exist", path.display());
    };
    if entry.kind != ManagedPathKind::File {
        bail!(
            "refusing to set permissions on non-file path: {}",
            path.display()
        );
    }
    set_checked_security(&entry.file, &security, left_out.as_ref())
        .wrap_err_with(|| format!("failed to set permissions on file {}", path.display()))
}

/// Leave out the owner that `path` has already, since setting it takes a right that the user may
/// lack, and return it for [`set_checked_security`]. An elevated run has the right, and sets the
/// owner in the same step as the access list.
fn leave_out_current_owner(path: &Path, security: &mut DesiredSecurity) -> Result<Option<Sid>> {
    if is_elevated() || security.owner.is_none() {
        return Ok(None);
    }
    let entry = open_existing(path, 0)?;
    let current = entry.as_ref().and_then(|entry| entry.security.owner());
    Ok(security.owner.take_if(|owner| current == Some(&*owner)))
}

/// Protect what the handle refers to. An owner that was left out is checked afterwards, when
/// nobody but the declared accounts can change it any more: another account could have put its
/// own file at the path, or taken the file, since the owner was read.
fn set_checked_security(
    file: &File,
    security: &DesiredSecurity,
    left_out: Option<&Sid>,
) -> Result<()> {
    set_security(file, security)?;
    if left_out.is_some() && FileSecurity::read(file)?.owner() != left_out {
        bail!("its owner changed while its permissions were being set");
    }
    Ok(())
}

/// The access a handle needs for [`set_security`].
fn security_access(security: &DesiredSecurity) -> u32 {
    let owner = security.owner.as_ref().map_or(0, |_| WRITE_OWNER);
    let access = security.access.as_ref().map_or(0, |_| WRITE_DAC);
    owner | access
}

fn create_directory(
    path: &Path,
    owner: Option<&str>,
    acl: Option<&Acl>,
    replace: bool,
) -> Result<()> {
    let mut security = resolve(owner, acl, true)?;
    if let Some(parent) = path.parent() {
        Parent::create(parent)
            .wrap_err_with(|| format!("failed to create directory {}", parent.display()))?;
    }
    let (parent, name) = Parent::of(path)?;
    let target = parent.directory.join(name);
    let mut existing = open_existing(&target, 0)?;
    if let Some(other) = existing.take_if(|entry| entry.kind != ManagedPathKind::Directory) {
        if !replace {
            bail!("refusing to replace non-directory path: {}", path.display());
        }
        remove_other(&target, other.kind)
            .wrap_err_with(|| format!("failed to replace {} with a directory", path.display()))?;
    }
    if existing.is_none() {
        // With its own list, it is closed to everyone else from the start.
        match &security.access {
            Some(_) => create_private_directory(&target),
            None => fs::create_dir(&target),
        }
        .wrap_err_with(|| format!("failed to create directory {}", path.display()))?;
    }
    drop(existing);
    let left_out = leave_out_current_owner(&target, &mut security)?;
    let Some(entry) = open_existing(&target, security_access(&security))? else {
        bail!("{} disappeared while it was being created", path.display());
    };
    if entry.kind != ManagedPathKind::Directory {
        bail!("{} changed while it was being created", path.display());
    }
    set_checked_security(&entry.file, &security, left_out.as_ref())
        .wrap_err_with(|| format!("failed to set permissions on directory {}", path.display()))
}

/// The entry to remove at `path`, or `None` when it or its parent is gone already.
fn open_for_removal(path: &Path) -> Result<Option<(Parent, Entry)>> {
    let (parent, name) = match Parent::of(path) {
        Ok(found) => found,
        Err(error) if is_not_found(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let entry = open_existing(&parent.directory.join(name), DELETE)?;
    Ok(entry.map(|entry| (parent, entry)))
}

fn is_not_found(error: &jdx_err::Report) -> bool {
    has_kind(error, io::ErrorKind::NotFound)
}

fn is_not_a_directory(error: &jdx_err::Report) -> bool {
    has_kind(error, io::ErrorKind::NotADirectory)
}

fn has_kind(error: &jdx_err::Report, kind: io::ErrorKind) -> bool {
    error.chain().any(|error| {
        error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == kind)
    })
}

fn remove_file(path: &Path) -> Result<()> {
    let Some((_parent, entry)) = open_for_removal(path)? else {
        return Ok(());
    };
    if entry.kind == ManagedPathKind::Directory {
        bail!("refusing to remove directory as a file: {}", path.display());
    }
    entry
        .delete()
        .wrap_err_with(|| format!("failed to remove file {}", path.display()))
}

fn remove_directory(path: &Path, recursive: bool) -> Result<()> {
    let Some((parent, entry)) = open_for_removal(path)? else {
        return Ok(());
    };
    if entry.kind != ManagedPathKind::Directory {
        bail!("refusing to remove non-directory path: {}", path.display());
    }
    if recursive {
        drop(entry);
        let name = path.file_name().expect("the parent was just opened");
        remove_tree(&parent.directory.join(name))
    } else {
        entry.delete().map_err(Into::into)
    }
    .wrap_err_with(|| format!("failed to remove directory {}", path.display()))
}

/// Remove a directory and what is in it, but not what its links point to. `fs::remove_dir_all`
/// does not use the privileges of an elevated run, so a subdirectory that keeps administrators
/// out would stop it halfway.
fn remove_tree(path: &Path) -> Result<()> {
    let directory = open_to_remove(path)?;
    if !directory.metadata()?.is_dir() {
        bail!("{} changed while it was being removed", path.display());
    }
    remove_contents(&directory, path)?;
    delete(&directory).wrap_err_with(|| format!("failed to remove {}", path.display()))
}

/// Empty the directory at `path`, whose handle keeps it from being moved.
fn remove_contents(directory: &File, path: &Path) -> Result<()> {
    for child in fs::read_dir(path)? {
        let path = path.join(child?.file_name());
        let Some(child) = open_child(directory, &path)? else {
            continue;
        };
        // A link to a directory is not a directory here.
        if child.metadata()?.is_dir() {
            remove_contents(&child, &path)?;
        }
        delete(&child).wrap_err_with(|| format!("failed to remove {}", path.display()))?;
    }
    Ok(())
}

/// Open what `path` names in `directory`, or `None` when it is gone. An empty directory can
/// become a link while it is open, and `path` would then lead out of it, so where the child
/// really is decides.
fn open_child(directory: &File, path: &Path) -> Result<Option<File>> {
    let child = match open_to_remove(path) {
        Err(error) if is_not_found(&error) => return Ok(None),
        child => child?,
    };
    if !is_in(&child, directory)? {
        bail!("{} changed while it was being removed", path.display());
    }
    Ok(Some(child))
}

fn open_to_remove(path: &Path) -> Result<File> {
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
    open_no_follow(path, DELETE | READ_ATTRIBUTES | SYNCHRONIZE, share)
        .wrap_err_with(|| format!("failed to open {}", path.display()))
}

pub(super) fn inspect_path(request: PrivilegedPathInspection) -> Result<PathInspection> {
    let path = validate_privileged_target(&request.path)?;
    let _privileges = BackupPrivileges::enable();
    // Held until the target has been read, so that it is the one inside them.
    let mut held = None;
    let target = match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if request.check_parent_symlinks && is_elevated() => {
            match walk(parent) {
                Ok(walk) if walk.missing.is_empty() => held.insert(walk).directory.join(name),
                Ok(_) => return Ok(PathInspection::Missing),
                // Nothing is below a file, so there is nothing to remove.
                Err(error) if is_not_a_directory(&error) && !request.check_metadata => {
                    return Ok(PathInspection::Missing);
                }
                Err(error) => {
                    return match error
                        .chain()
                        .find_map(|error| error.downcast_ref::<UntrustedLink>())
                    {
                        Some(UntrustedLink(link)) => Ok(PathInspection::UntrustedParent {
                            symlink: link.clone(),
                        }),
                        None => Err(error),
                    };
                }
            }
        }
        _ => path,
    };
    let access = request.expected_content.as_ref().map_or(0, |_| READ_DATA);
    let Some(entry) = open_existing(&target, access)? else {
        if request.check_metadata {
            refuse_below_file(&target)?;
        }
        return Ok(PathInspection::Missing);
    };
    if let Some(walk) = &held {
        // An empty directory can become a link while it is held.
        let directory = walk.held.last().expect("a walk opens the root");
        if !is_in(&entry.file, directory)? {
            return Ok(PathInspection::UntrustedParent {
                symlink: walk.directory.clone(),
            });
        }
    }
    let content_matches =
        match &request.expected_content {
            Some(expected) if entry.kind == ManagedPathKind::File => Some(
                content_matches_declared(&request, expected, &entry.read()?)?,
            ),
            _ => None,
        };
    Ok(PathInspection::Present {
        kind: entry.kind,
        current: format!("{} {}", entry.kind.as_str(), entry.security.describe()),
        metadata_matches: !request.check_metadata
            || entry.security.matches(
                request.owner.as_deref(),
                request.acl.as_ref(),
                request.directory,
            )?,
        content_matches,
    })
}

/// Fail when a file is where a directory above `path` would be, which Windows reports like a
/// missing one. Nothing can be created there, and it is better to say so before the first change.
fn refuse_below_file(path: &Path) -> Result<()> {
    for ancestor in path.ancestors().skip(1) {
        match fs::metadata(ancestor) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Ok(metadata) if !metadata.is_dir() => {
                return Err(io::Error::from(io::ErrorKind::NotADirectory))
                    .wrap_err_with(|| format!("failed to open directory {}", ancestor.display()));
            }
            _ => break,
        }
    }
    Ok(())
}

/// Whether an account other than the user's has to own a path, which only an elevated run can
/// arrange.
pub(super) fn owner_needs_elevation(owner: Option<&str>) -> Result<bool> {
    let Some(owner) = owner else {
        return Ok(false);
    };
    Ok(!is_elevated() && Sid::lookup(owner)? != Some(Sid::current_user()?))
}

fn names_unknown_account(owner: Option<&str>, acl: Option<&Acl>) -> Result<bool> {
    for name in owner
        .into_iter()
        .chain(acl.into_iter().flat_map(Acl::keys).map(String::as_str))
    {
        if Sid::lookup(name)?.is_none() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The directories that earlier changes of a batch create, or give an access list, which decide
/// what the later ones may do inside them.
#[derive(Default)]
pub(super) struct PlannedDirectories(Vec<PlannedDirectory>);

struct PlannedDirectory {
    path: PathBuf,
    created: bool,
    acl: Option<Acl>,
}

impl PlannedDirectories {
    /// Count on a change having been made. Only one to a present directory affects others.
    pub(super) fn add(&mut self, request: &PrivilegedPathInspection, inspection: &PathInspection) {
        let created = !matches!(
            inspection,
            PathInspection::Present {
                kind: ManagedPathKind::Directory,
                ..
            }
        );
        if request.directory && request.check_metadata && (created || request.acl.is_some()) {
            self.0.push(PlannedDirectory {
                path: self.locate(&request.path, false),
                created,
                acl: request.acl.clone(),
            });
        }
    }

    fn get(&self, path: &Path) -> Option<&PlannedDirectory> {
        self.0.iter().find(|planned| planned.path == path)
    }

    /// Where `path` leads once the changes are made, through the links on the way to it, and
    /// through one at its end only with `follow`. The other methods take paths from here, so that
    /// one place has one path.
    fn locate(&self, path: &Path, follow: bool) -> PathBuf {
        let located = match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => self.locate(parent, true).join(name),
            _ => path.to_path_buf(),
        };
        let is_link = || fs::symlink_metadata(&located).is_ok_and(|metadata| metadata.is_symlink());
        if self.is_new(&located) || !follow && is_link() {
            return located;
        }
        fs::canonicalize(&located).unwrap_or(located)
    }

    /// Whether this user may remove what is at `path`. Rights to its directory can stand in for
    /// `DELETE`, but not for the `SYNCHRONIZE` that every open asks for.
    fn allow_removal(&self, path: &Path) -> Result<bool> {
        Ok(self.allow(path, DELETE)?
            || self.allow(path, 0)?
                && path
                    .parent()
                    .map_or(Ok(true), |parent| self.allow(parent, DELETE_CHILD))?)
    }

    /// Whether `path` is in or below a directory that the changes create. What is found there now
    /// is behind a link that the directory replaces, so it does not count.
    fn is_new(&self, path: &Path) -> bool {
        self.0
            .iter()
            .any(|planned| planned.created && path.starts_with(&planned.path))
    }

    fn affect(&self, path: &Path) -> bool {
        self.0.iter().any(|planned| path.starts_with(&planned.path))
    }

    /// Whether this user may open `path` with `access` once the changes are made.
    fn allow(&self, path: &Path, access: u32) -> Result<bool> {
        let missing = || {
            fs::symlink_metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        };
        if !self.affect(path) && !missing() {
            return Ok(may_open(path, access));
        }
        match self.security(path) {
            Ok(security) => opens(&security, access, || {
                path.parent()
                    .map_or(Ok(false), |parent| self.allow(parent, READ_DATA))
            }),
            Err(error) if is_permission_denied(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// What protects `path` once the changes are made. What does not exist is taken for a
    /// directory that this user creates.
    fn security(&self, path: &Path) -> Result<ExpectedSecurity> {
        let planned = self.get(path);
        let existing = if self.is_new(path) {
            None
        } else {
            Entry::open(path, 0)?
        };
        if let Some(acl) = planned.and_then(|planned| planned.acl.as_ref()) {
            let owner = existing.as_ref().and_then(|entry| entry.security.owner());
            return ExpectedSecurity::declared(owner, acl);
        }
        let parent = path.parent().filter(|parent| {
            // Without a change above it, what Windows reports is what it stays.
            existing.is_none() || self.affect(parent)
        });
        match (parent, &existing) {
            (Some(parent), None) => Ok(self.security(parent)?.inherited(None, true)?),
            (Some(parent), Some(entry)) if !entry.security.is_protected() => {
                let directory = entry.kind == ManagedPathKind::Directory;
                Ok(self
                    .security(parent)?
                    .inherited(Some(&entry.security), directory)?)
            }
            (_, Some(entry)) => Ok(ExpectedSecurity::of(&entry.file)?),
            (None, None) => Err(io::Error::from(io::ErrorKind::NotFound).into()),
        }
    }
}

/// Whether this user may open what `security` protects with `access`. Every open asks for
/// `SYNCHRONIZE` and `READ_ATTRIBUTES` too. Even an owner needs an entry for the first, and
/// listing the parent directory stands in for the second.
fn opens(
    security: &ExpectedSecurity,
    access: u32,
    lists_parent: impl FnOnce() -> Result<bool>,
) -> Result<bool> {
    let access = access | SYNCHRONIZE;
    Ok(security.allows(access | READ_ATTRIBUTES)? || security.allows(access)? && lists_parent()?)
}

/// Whether a run that is not elevated would be refused this change after the `planned` ones. It
/// asks Windows by opening what the change opens, or by checking the access lists that the
/// planned changes lead to, and changes nothing.
pub(super) fn change_needs_elevation(
    request: &PrivilegedPathInspection,
    inspection: &PathInspection,
    planned: &PlannedDirectories,
) -> Result<bool> {
    if is_elevated() {
        return Ok(false);
    }
    let path = &planned.locate(&request.path, false);
    let inspection = if planned.is_new(path) {
        &PathInspection::Missing
    } else {
        inspection
    };
    let allows = |path: &Path, access| planned.allow(path, access);
    let parent_allows = |access| {
        path.parent()
            .map_or(Ok(true), |parent| allows(parent, access))
    };
    let removable = || planned.allow_removal(path);
    // A directory without its own list is opened again with the one it inherits.
    let opens_when_created = || {
        let Some(parent) = path.parent().filter(|_| request.acl.is_none()) else {
            return Ok(true);
        };
        match planned.security(parent) {
            Ok(parent) => opens(&parent.inherited(None, true)?, READ_CONTROL, || {
                Ok(parent.allows(READ_DATA)?)
            }),
            // Not known. Creating it would tell, but leave it behind if it cannot be opened.
            Err(error) if is_permission_denied(&error) => Ok(false),
            Err(error) => Err(error),
        }
    };
    let owner_refused = || owner_needs_elevation(request.owner.as_deref());
    Ok(match inspection {
        PathInspection::NeedsElevation => true,
        PathInspection::UntrustedParent { .. } => false,
        PathInspection::Missing if !request.check_metadata => false,
        PathInspection::Missing if request.directory => {
            if owner_refused()? {
                return Ok(true);
            }
            // What is missing on the way is created too, each inside the one above it.
            for ancestor in path.ancestors().skip(1) {
                if !allows(ancestor, ADD_SUBDIRECTORY)? {
                    return Ok(true);
                }
                if planned.get(ancestor).is_some() || !planned.is_new(ancestor) && ancestor.exists()
                {
                    break;
                }
            }
            !opens_when_created()?
        }
        PathInspection::Missing => {
            request.expected_content.is_some() && (owner_refused()? || !parent_allows(WRITE_DATA)?)
        }
        PathInspection::Present { .. } if !request.check_metadata => {
            !removable()? || request.recursive && !tree_is_removable(path, planned)?
        }
        PathInspection::Present {
            kind,
            metadata_matches,
            content_matches,
            ..
        } => {
            let same_kind = (*kind == ManagedPathKind::Directory) == request.directory;
            if request.expected_content.is_some() {
                // A block is put into the content that is there.
                let read = READ_CONTROL | request.block.as_ref().map_or(0, |_| READ_DATA);
                let keeps_foreign_owner = || -> Result<bool> {
                    Ok(request.block.is_some()
                        && request.owner.is_none()
                        && match open_existing(path, 0)? {
                            Some(entry) => foreign_owner(&entry)?.is_some(),
                            None => false,
                        })
                };
                (!metadata_matches || *content_matches != Some(true))
                    && (owner_refused()?
                        || !parent_allows(WRITE_DATA)?
                        || !removable()?
                        || !allows(path, read)?
                        || keeps_foreign_owner()?)
            } else if same_kind {
                let refused = || -> Result<bool> {
                    // One that this run creates first, which takes the rights too.
                    if names_unknown_account(request.owner.as_deref(), request.acl.as_ref())? {
                        return Ok(!is_elevated());
                    }
                    let mut security =
                        resolve(request.owner.as_deref(), request.acl.as_ref(), true)?;
                    leave_out_current_owner(path, &mut security)?;
                    // Only an owner that changes takes administrator rights.
                    Ok(security.owner.is_some() && owner_refused()?
                        || !allows(path, security_access(&security))?)
                };
                !metadata_matches && refused()?
            } else {
                // Replaced by a directory
                owner_refused()?
                    || !parent_allows(ADD_SUBDIRECTORY)?
                    || !removable()?
                    || !opens_when_created()?
            }
        }
    })
}

/// Whether this user may remove everything in `directory`.
fn tree_is_removable(directory: &Path, planned: &PlannedDirectories) -> Result<bool> {
    // An earlier change may take away the right to list it, which it still gives now.
    if !planned.allow(directory, READ_DATA)? {
        return Ok(false);
    }
    let children = match fs::read_dir(directory) {
        Ok(children) => children,
        Err(error) => return Ok(error.kind() != io::ErrorKind::PermissionDenied),
    };
    for child in children {
        let child = child?;
        let path = child.path();
        if !planned.allow_removal(&path)?
            || child.file_type()?.is_dir() && !tree_is_removable(&path, planned)?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Say what to do about a change that was refused for lack of rights.
pub(super) fn explain_refusal(error: jdx_err::Report, description: &str) -> jdx_err::Report {
    if is_elevated() || !is_permission_denied(&error) {
        return error;
    }
    error.wrap_err(format!("cannot {description}: {ELEVATION_HINT}"))
}

#[cfg(test)]
mod tests;
