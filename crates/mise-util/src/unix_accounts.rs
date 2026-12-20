//! Lookups in the user and group databases, through NSS or Directory Services.
//!
//! Use these instead of `nix::unistd::{User, Group}`'s own constructors, which
//! report every nonzero result of the `get*_r` functions as a failure. Some NSS
//! modules answer that way for a name they do not have: `sss` with no sssd to
//! ask leaves `ENOENT`, so a group that does not exist would not look absent.

use nix::errno::Errno;
use nix::unistd::{Gid, Group, Uid, User};

pub fn user_by_name(name: &str) -> nix::Result<Option<User>> {
    absent_as_none(User::from_name(name))
}

pub fn user_by_uid(uid: Uid) -> nix::Result<Option<User>> {
    absent_as_none(User::from_uid(uid))
}

pub fn group_by_name(name: &str) -> nix::Result<Option<Group>> {
    absent_as_none(Group::from_name(name))
}

pub fn group_by_gid(gid: Gid) -> nix::Result<Option<Group>> {
    absent_as_none(Group::from_gid(gid))
}

/// The supplementary groups of this process. `nix::unistd::getgroups` does not
/// exist on macOS, so this asks libc.
pub fn process_groups() -> nix::Result<Vec<Gid>> {
    // SAFETY: a null buffer of size zero asks for the number of groups and
    // writes nothing.
    let count = unsafe { nix::libc::getgroups(0, std::ptr::null_mut()) };
    if count < 0 {
        return Err(Errno::last());
    }
    let mut groups: Vec<nix::libc::gid_t> = vec![0; count as usize];
    // SAFETY: `groups` holds `count` values, and getgroups fails instead of
    // writing more than that.
    let count = unsafe { nix::libc::getgroups(count, groups.as_mut_ptr()) };
    if count < 0 {
        return Err(Errno::last());
    }
    groups.truncate(count as usize);
    Ok(groups.into_iter().map(Gid::from_raw).collect())
}

/// Whether this process may give a file it owns group `gid`: its effective
/// group or one of its supplementary groups.
pub fn process_has_group(gid: Gid) -> nix::Result<bool> {
    Ok(gid == nix::unistd::getegid() || process_groups()?.contains(&gid))
}

/// Errors getpwnam_r(3) lists as meaning "the name or ID was not found". It
/// lists `EPERM` too, but that stays an error: a lookup this user is denied may
/// succeed as root, and callers retry it with elevation.
fn absent_as_none<T>(result: nix::Result<Option<T>>) -> nix::Result<Option<T>> {
    match result {
        Err(Errno::ENOENT | Errno::ESRCH | Errno::EBADF) => Ok(None),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_found_errors_are_none() {
        for errno in [Errno::ENOENT, Errno::ESRCH, Errno::EBADF] {
            assert_eq!(absent_as_none::<()>(Err(errno)), Ok(None), "{errno}");
        }
    }

    #[test]
    fn lookup_failures_stay_errors() {
        for errno in [Errno::EPERM, Errno::EACCES, Errno::EIO, Errno::EMFILE] {
            assert_eq!(absent_as_none::<()>(Err(errno)), Err(errno));
        }
    }

    #[test]
    fn the_process_has_its_own_groups() {
        assert!(process_has_group(nix::unistd::getegid()).unwrap());
        for gid in process_groups().unwrap() {
            assert!(process_has_group(gid).unwrap());
        }
    }

    #[test]
    fn finds_the_current_account() {
        let user = user_by_uid(nix::unistd::getuid()).unwrap().unwrap();
        assert_eq!(user_by_name(&user.name).unwrap().unwrap().uid, user.uid);
    }
}
