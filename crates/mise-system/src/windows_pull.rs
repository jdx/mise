//! Paths used by a pull task running as LocalSystem.

use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf, Prefix};

use jdx_err::{Result, WrapErr, bail};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_READ_ATTRIBUTES};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

use crate::windows_security::{
    FileSecurity, READ_CONTROL, SHARE_ALL, WRITE_OWNER, create_directory_with_sddl, open_no_follow,
    resolve, set_security,
};

// Keep other users out of the checkout and log as well as the pin. In
// particular, don't inherit ProgramData's grants to all local users.
// Limit OWNER RIGHTS to reading the ACL. The default owner of newly
// created children can be the individual account even in an elevated
// process. It must not have implicit permission to rewrite the ACL.
const PULL_ACL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;RC;;;OW)";

/// Give newly created inputs a machine owner before publishing them.
/// Never change ownership of an existing pin or repository to make it pass
/// the checks. Another user might already have changed its contents.
pub(super) fn own_new_input(path: &Path) -> Result<()> {
    if super::is_privileged()? {
        let file = open_no_follow(path, READ_CONTROL | WRITE_OWNER, SHARE_ALL)?;
        if FileSecurity::read(&file)?.admin_only(false) {
            return Ok(());
        }
        let administrators = resolve(Some("S-1-5-32-544"), None, false)?;
        set_security(&file, &administrators)
            .wrap_err_with(|| format!("setting the Administrators owner on {}", path.display()))?;
    }
    Ok(())
}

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

/// The Program Files directory. `%ProgramFiles%` can name another one.
pub fn program_files() -> Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath};

    let mut raw = std::ptr::null_mut();
    // SAFETY: a null token stands for the current user, and raw receives a
    // string that ends in a null, which CoTaskMemFree takes back either way.
    let (result, path) = unsafe {
        let result =
            SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, std::ptr::null_mut(), &mut raw);
        let path = (result >= 0 && !raw.is_null()).then(|| {
            let len = (0..).take_while(|&i| *raw.add(i) != 0).count();
            std::ffi::OsString::from_wide(std::slice::from_raw_parts(raw, len))
        });
        CoTaskMemFree(raw.cast());
        (result, path)
    };
    path.map(PathBuf::from)
        .ok_or_else(|| jdx_err::err!("cannot locate Program Files ({result:#x})"))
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

/// Whether a file created in this directory is protected as well. One that
/// inherits its access list, as in Program Files, can give the account that
/// creates a file full control of it.
pub fn check_install_dir(path: &Path) -> Result<()> {
    check_path(path, Check::PullDir)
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

/// Allow an administrator and SYSTEM to use each other's checkout, for
/// this command only. Never add an exception for a user-writable tree.
pub(super) fn trust_repository(command: &mut std::process::Command, path: &Path) -> Result<()> {
    super::check_repository(path)?;
    let path = path.to_string_lossy().replace('\\', "/");
    command.args(["-c", &format!("safe.directory={path}")]);
    Ok(())
}

/// Git for Windows ships its own verifier alongside cmd/git.exe. Prefer
/// it: the Windows inbox OpenSSH can hang reading Git's verification pipe.
/// Git can also launch its bundled ssh before any signature is verified.
pub(super) fn git_ssh_keygen(git: &Path) -> Result<Option<PathBuf>> {
    let Some(root) = git.parent().and_then(Path::parent) else {
        return Ok(None);
    };
    let bin = root.join(r"usr\bin");
    let check = |name: &str| -> Result<Option<PathBuf>> {
        let path = bin.join(name);
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
            Ok(_) => {
                check_executable(&path)?;
                Ok(Some(path))
            }
        }
    };
    check("ssh.exe")?;
    check("ssh-keygen.exe")
}

/// Keep the definition inside the protected directory until schtasks
/// has read it.
pub fn definition(dir: &Path, xml: &str) -> Result<tempfile::TempPath> {
    use std::io::Write;
    let mut file = tempfile::Builder::new().suffix(".xml").tempfile_in(dir)?;
    file.write_all(&crate::scheduled_tasks::encode_xml(xml))?;
    // schtasks opens the XML exclusively. Keep the cleanup guard, but
    // close our handle before it starts.
    Ok(file.into_temp_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schtasks_can_open_the_definition_exclusively() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = tempfile::tempdir().unwrap();
        let xml = definition(root.path(), "<Task/>").unwrap();
        let path = xml.to_path_buf();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        drop(file);
        drop(xml);
        assert!(!path.exists());
    }

    #[test]
    fn only_a_missing_bundled_verifier_allows_fallback() {
        let root = tempfile::tempdir().unwrap();
        let git = root.path().join(r"cmd\git.exe");
        assert!(git_ssh_keygen(&git).unwrap().is_none());
        std::fs::create_dir_all(root.path().join(r"usr\bin\ssh-keygen.exe")).unwrap();
        assert!(git_ssh_keygen(&git).is_err());
    }
}
