//! Paths used by a pull task running as LocalSystem.

use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf, Prefix};

use jdx_err::{Result, WrapErr, bail};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_READ_ATTRIBUTES};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

use crate::windows_security::{
    FileSecurity, READ_CONTROL, SHARE_ALL, create_directory_with_sddl, open_no_follow,
};

// Keep other users out of the checkout and log as well as the pin. In
// particular, don't inherit ProgramData's grants to all local users.
const PULL_ACL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// Don't let the caller's current directory or PATH select schtasks.exe.
pub fn schtasks() -> Result<PathBuf> {
    let mut buf = [0u16; 260];
    // SAFETY: buf holds the specified number of UTF-16 code units.
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len == 0 || len >= buf.len() {
        bail!("cannot locate the Windows system directory");
    }
    Ok(PathBuf::from(String::from_utf16(&buf[..len])?).join("schtasks.exe"))
}

#[derive(Clone, Copy, PartialEq)]
enum Check {
    Input,
    PullDir,
    Existing,
    Create,
}

fn check_path(path: &Path, mode: Check) -> Result<()> {
    let mut components = path.components();
    if !matches!(components.next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        || components.next() != Some(Component::RootDir)
        || components.any(|part| !matches!(part, Component::Normal(_)))
    {
        bail!(
            "pull mode needs an absolute local drive path: {}",
            path.display()
        );
    }
    // Inspect parents first. Never follow a junction, even inside a
    // directory with a trusted owner. Create with the final ACL in place,
    // so there is no window for another user to plant a file.
    for part in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let open = || open_no_follow(part, READ_CONTROL | FILE_READ_ATTRIBUTES, SHARE_ALL);
        let file = match open() {
            Err(e) if mode == Check::Existing && e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(());
            }
            Err(e) if mode == Check::Create && e.kind() == std::io::ErrorKind::NotFound => {
                create_directory_with_sddl(part, PULL_ACL)
                    .wrap_err_with(|| format!("creating {}", part.display()))?;
                open()
            }
            result => result,
        }
        .wrap_err_with(|| format!("opening {}", part.display()))?;
        if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            bail!("refusing {}: it is a reparse point", part.display());
        }
        let acl = FileSecurity::read(&file)?;
        if !acl.admin_only(part != path)
            || (mode != Check::Input && part == path && !acl.is_protected())
        {
            bail!(
                "refusing {}: pull mode needs administrator-owned paths that other users cannot change and a pull directory with inheritance disabled",
                part.display()
            );
        }
    }
    Ok(())
}

/// Check the existing prefix before install reads the previous pin.
pub fn check_existing(paths: &super::Paths) -> Result<()> {
    check_path(&paths.dir, Check::Existing)?;
    if std::fs::symlink_metadata(paths.pin()).is_ok() {
        check_admin_path(&paths.pin())?;
    }
    Ok(())
}

pub(super) fn check_dir(path: &Path, create: bool) -> Result<()> {
    check_path(
        path,
        if create {
            Check::Create
        } else {
            Check::PullDir
        },
    )
}

pub(super) fn check_admin_path(path: &Path) -> Result<()> {
    check_path(path, Check::Input)
}

pub fn check_executable(path: &Path) -> Result<()> {
    if !path.is_file()
        || !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        bail!(
            "expected a mise executable ending in .exe: {}",
            path.display()
        );
    }
    // A writable program directory would let another user plant a DLL.
    if let Some(parent) = path.parent() {
        check_admin_path(parent)?;
    }
    check_admin_path(path)
}

/// Git for Windows ships its own verifier alongside cmd/git.exe. Prefer
/// it: the Windows inbox OpenSSH can hang reading Git's verification pipe.
pub(super) fn git_ssh_keygen(git: &Path) -> Option<PathBuf> {
    let verifier = git.parent()?.parent()?.join(r"usr\bin\ssh-keygen.exe");
    check_executable(&verifier).ok().map(|()| verifier)
}

/// Keep the definition inside the protected directory until schtasks
/// has read it.
pub fn definition(dir: &Path, xml: &str) -> Result<tempfile::NamedTempFile> {
    use std::io::Write;
    let mut file = tempfile::Builder::new().suffix(".xml").tempfile_in(dir)?;
    file.write_all(&crate::scheduled_tasks::encode_xml(xml))?;
    Ok(file)
}
