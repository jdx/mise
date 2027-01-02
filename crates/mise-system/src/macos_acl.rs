//! Reads macOS access control lists, for checks that only root can change a
//! path. Mode bits do not tell the whole story on macOS: an ACL entry can let
//! another user write a file, or add, remove and replace the entries of a
//! directory, whatever the mode says.

use std::ffi::{CString, c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use jdx_err::{Result, bail, err};
use nix::errno::Errno;

/// `ACL_TYPE_EXTENDED` from `<sys/acl.h>`, the only ACL type macOS has.
const ACL_TYPE_EXTENDED: c_int = 0x100;
const ACL_FIRST_ENTRY: c_int = 0;
const ACL_NEXT_ENTRY: c_int = -1;
const ACL_EXTENDED_ALLOW: c_int = 1;
/// `ID_TYPE_UID` from `<membership.h>`.
const ID_TYPE_UID: c_int = 0;

/// The permissions that change a file or a directory's entries: `write` and
/// `add_file`, `append` and `add_subdirectory`, `delete`, `delete_child`,
/// `writeattr`, `writeextattr`, `writesecurity` and `chown`.
const CHANGES: u64 =
    (1 << 2) | (1 << 4) | (1 << 5) | (1 << 6) | (1 << 8) | (1 << 10) | (1 << 12) | (1 << 13);

type Acl = *mut c_void;
type AclEntry = *mut c_void;

unsafe extern "C" {
    fn acl_get_link_np(path: *const c_char, acl_type: c_int) -> Acl;
    fn acl_get_entry(acl: Acl, entry_id: c_int, entry: *mut AclEntry) -> c_int;
    fn acl_get_tag_type(entry: AclEntry, tag: *mut c_int) -> c_int;
    fn acl_get_permset_mask_np(entry: AclEntry, mask: *mut u64) -> c_int;
    fn acl_get_qualifier(entry: AclEntry) -> *mut c_void;
    fn acl_free(obj: *mut c_void) -> c_int;
    fn mbr_uuid_to_id(uuid: *const u8, id: *mut u32, id_type: *mut c_int) -> c_int;
}

/// Frees what the ACL functions allocate.
struct Owned(*mut c_void);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the pointer came from an ACL function that allocates with
        // `acl_free` as its release, and is freed once
        unsafe { acl_free(self.0) };
    }
}

/// Describes the first entry of `path`'s ACL that lets anyone but root change
/// it, or returns `None` when no entry does. A link's own ACL is read, not its
/// target's. Entries that only children inherit count too: whatever root
/// creates in the directory would get them. An ACL that cannot be read is an
/// error, so callers fail closed.
pub fn others_can_change(path: &Path) -> Result<Option<String>> {
    other_grant(path, CHANGES)
}

/// ACL_READ_DATA on a file, ACL_LIST_DIRECTORY on a directory. Includes
/// grants inherited by files created inside a private directory.
pub fn others_can_read(path: &Path) -> Result<Option<String>> {
    other_grant(path, 1 << 1)
}

fn other_grant(path: &Path, permissions: u64) -> Result<Option<String>> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| err!("{} contains a NUL byte", path.display()))?;
    // SAFETY: `c_path` is a NUL-terminated string that outlives the call
    let acl = unsafe { acl_get_link_np(c_path.as_ptr(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        return match Errno::last() {
            // the path has no ACL; that it exists was checked before
            Errno::ENOENT if std::fs::symlink_metadata(path).is_ok() => Ok(None),
            err => bail!(
                "reading the access control list of {}: {err}",
                path.display()
            ),
        };
    }
    let acl = Owned(acl);
    let mut entry: AclEntry = std::ptr::null_mut();
    let mut which = ACL_FIRST_ENTRY;
    loop {
        // SAFETY: `acl.0` is a live ACL and `entry` a place for one entry
        if unsafe { acl_get_entry(acl.0, which, &mut entry) } != 0 {
            return match Errno::last() {
                // past the last entry
                Errno::EINVAL => Ok(None),
                err => bail!(
                    "reading the access control list of {}: {err}",
                    path.display()
                ),
            };
        }
        which = ACL_NEXT_ENTRY;
        let mut tag: c_int = 0;
        let mut mask: u64 = 0;
        // SAFETY: `entry` belongs to the live ACL, and both outputs are valid
        let read = unsafe {
            acl_get_tag_type(entry, &mut tag) == 0 && acl_get_permset_mask_np(entry, &mut mask) == 0
        };
        if !read {
            bail!(
                "reading the access control list of {}: {}",
                path.display(),
                Errno::last()
            );
        }
        if tag != ACL_EXTENDED_ALLOW || mask & permissions == 0 {
            continue;
        }
        if !names_root(entry)? {
            return Ok(Some(format!(
                "an access control list entry grants another user or group {}",
                describe(mask & permissions)
            )));
        }
    }
}

/// Whether an entry's qualifier is the user root. Group 0 can have members
/// besides root, so a group never is.
fn names_root(entry: AclEntry) -> Result<bool> {
    // SAFETY: `entry` belongs to a live ACL; the qualifier is a 16-byte UUID
    let qualifier = unsafe { acl_get_qualifier(entry) };
    if qualifier.is_null() {
        bail!("reading an access control list entry: {}", Errno::last());
    }
    let qualifier = Owned(qualifier);
    let mut id: u32 = u32::MAX;
    let mut id_type: c_int = -1;
    // SAFETY: the qualifier is a UUID that `Owned` keeps alive for the call
    let status = unsafe { mbr_uuid_to_id(qualifier.0.cast(), &mut id, &mut id_type) };
    Ok(status == 0 && id_type == ID_TYPE_UID && id == 0)
}

/// Names the permissions in `mask` the way `ls -le` does.
fn describe(mask: u64) -> String {
    [
        (1 << 1, "read/list"),
        (1 << 2, "write/add_file"),
        (1 << 4, "delete"),
        (1 << 5, "append/add_subdirectory"),
        (1 << 6, "delete_child"),
        (1 << 8, "writeattr"),
        (1 << 10, "writeextattr"),
        (1 << 12, "writesecurity"),
        (1 << 13, "chown"),
    ]
    .into_iter()
    .filter(|(bit, _)| mask & bit != 0)
    .map(|(_, name)| name)
    .collect::<Vec<_>>()
    .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// Applies an ACL entry with `chmod +a`, or returns false when this host
    /// does not allow it.
    fn chmod_acl(args: &[&str], path: &Path) -> bool {
        Command::new("/bin/chmod")
            .args(args)
            .arg(path)
            .status()
            .is_ok_and(|status| status.success())
    }

    /// Removes every ACL entry under a directory when dropped. A deny entry
    /// left behind stops the temporary directory from deleting the file, and
    /// that failure is silent, so it would pile up on a shared runner.
    struct ClearAcls<'a>(&'a Path);

    impl Drop for ClearAcls<'_> {
        fn drop(&mut self) {
            let _ = Command::new("/bin/chmod").arg("-RN").arg(self.0).status();
        }
    }

    #[test]
    fn plain_paths_have_no_entries() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(others_can_change(dir.path()).unwrap(), None);
        assert!(others_can_change(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn entries_that_grant_changes_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let _clear = ClearAcls(dir.path());
        let file = dir.path().join("pin.toml");
        std::fs::write(&file, "").unwrap();
        // a deny entry and a read-only grant change nothing
        if !chmod_acl(&["+a", "everyone deny delete"], &file) {
            eprintln!("skipping: chmod +a is not permitted here");
            return;
        }
        assert!(chmod_acl(&["+a", "everyone allow read,readattr"], &file));
        assert_eq!(others_can_change(&file).unwrap(), None);
        assert!(others_can_read(&file).unwrap().is_some());
        assert!(chmod_acl(&["+a", "everyone allow append"], &file));
        let found = others_can_change(&file).unwrap().unwrap();
        assert!(found.contains("append"), "{found}");

        // a directory entry that lets others replace what is in it
        let sub = dir.path().join("pull");
        std::fs::create_dir(&sub).unwrap();
        assert!(chmod_acl(&["+a", "everyone allow delete_child"], &sub));
        let found = others_can_change(&sub).unwrap().unwrap();
        assert!(found.contains("delete_child"), "{found}");

        // an entry only children inherit still counts
        let inherit = dir.path().join("inherit");
        std::fs::create_dir(&inherit).unwrap();
        assert!(chmod_acl(
            &["+a", "everyone allow write,file_inherit,only_inherit"],
            &inherit
        ));
        assert!(others_can_change(&inherit).unwrap().is_some());

        // a grant to root alone is fine
        let root = dir.path().join("root");
        std::fs::write(&root, "").unwrap();
        assert!(chmod_acl(&["+a", "user:root allow write,delete"], &root));
        assert_eq!(others_can_change(&root).unwrap(), None);
    }

    /// The link's own ACL is read, not its target's.
    #[test]
    fn links_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, "").unwrap();
        if !chmod_acl(&["+a", "everyone allow write"], &target) {
            eprintln!("skipping: chmod +a is not permitted here");
            return;
        }
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(others_can_change(&target).unwrap().is_some());
        assert_eq!(others_can_change(&link).unwrap(), None);
        assert!(chmod_acl(&["-h", "+a", "everyone allow delete"], &link));
        assert!(others_can_change(&link).unwrap().is_some());
    }
}
