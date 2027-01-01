//! The local users and groups of a Windows computer, through its network management functions,
//! which also work without a network.

use std::ffi::OsStr;
use std::io;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_MEMBER_IN_ALIAS, ERROR_MEMBER_NOT_IN_ALIAS, ERROR_NO_SUCH_ALIAS, HANDLE,
    WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::NetworkManagement::NetManagement::*;
use windows_sys::Win32::NetworkManagement::NetManagement::{
    NERR_GroupExists as GROUP_EXISTS, NERR_GroupNotFound as GROUP_NOT_FOUND,
    NERR_PasswordTooShort as PASSWORD_TOO_SHORT, NERR_Success as SUCCESS,
    NERR_UserExists as USER_EXISTS, NERR_UserNotFound as USER_NOT_FOUND,
};
use windows_sys::Win32::Security::PSID;
use windows_sys::Win32::System::Threading::{
    AddSIDToBoundaryDescriptor, ClosePrivateNamespace, CreateBoundaryDescriptorW, CreateMutexW,
    CreatePrivateNamespaceW, DeleteBoundaryDescriptor, OpenPrivateNamespaceW, ReleaseMutex,
    WaitForSingleObject,
};
use zeroize::Zeroizing;

use crate::windows_security::{Descriptor, Sid, text, wide};

pub(crate) struct User {
    pub(crate) sid: Sid,
    pub(crate) full_name: String,
}

/// How long to wait for another run of mise that changes accounts.
const LOCK_TIMEOUT_MS: u32 = 60_000;

/// Held by the one process of this computer that changes accounts.
pub(crate) struct Lock {
    // Closed in this order.
    mutex: Mutex,
    _namespace: Namespace,
}

impl Lock {
    pub(crate) fn take() -> io::Result<Self> {
        Self::take_within(LOCK_TIMEOUT_MS)
    }

    fn take_within(timeout_ms: u32) -> io::Result<Self> {
        let lock = Self {
            _namespace: Namespace::enter()?,
            mutex: Mutex::open()?,
        };
        // SAFETY: the handle is valid
        match unsafe { WaitForSingleObject(lock.mutex.0, timeout_ms) } {
            // Abandoned is when the process that held it ended early.
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(lock),
            WAIT_TIMEOUT => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "another run of mise is changing them",
            )),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

/// Where the lock has its name. Only administrators can enter it, so that no other user can take
/// the name first and keep mise from getting the lock.
struct Namespace(HANDLE);

const LOCK_NAMESPACE: &str = "mise-accounts";

impl Namespace {
    fn enter() -> io::Result<Self> {
        let name = wide(OsStr::new(LOCK_NAMESPACE))?;
        // SAFETY: the name is NUL-terminated
        let mut boundary = unsafe { CreateBoundaryDescriptorW(name.as_ptr(), 0) };
        if boundary.is_null() {
            return Err(io::Error::last_os_error());
        }
        let entered = Self::enter_within(&mut boundary, &name);
        // SAFETY: created above, and deleted once
        unsafe { DeleteBoundaryDescriptor(boundary) };
        entered
    }

    fn enter_within(boundary: &mut HANDLE, name: &[u16]) -> io::Result<Self> {
        Sid::administrators().with_raw(|administrators| {
            // SAFETY: the boundary and the SID are valid
            if unsafe { AddSIDToBoundaryDescriptor(boundary, administrators) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        })?;
        let descriptor = Descriptor::from_sddl(LOCK_ACCESS)?;
        // Another process can create it, or as its last user close it, between the two calls.
        for _ in 0..10 {
            // SAFETY: the boundary, name and descriptor outlive the calls
            let namespace = unsafe {
                let created =
                    CreatePrivateNamespaceW(&descriptor.attributes(), *boundary, name.as_ptr());
                if created.is_null() {
                    OpenPrivateNamespaceW(*boundary, name.as_ptr())
                } else {
                    created
                }
            };
            if !namespace.is_null() {
                return Ok(Self(namespace));
            }
        }
        Err(io::Error::last_os_error())
    }
}

impl Drop for Namespace {
    fn drop(&mut self) {
        // SAFETY: opened by this process, and closed once
        unsafe { ClosePrivateNamespace(self.0, 0) };
    }
}

/// Full access to the lock for administrators and the system.
const LOCK_ACCESS: &str = "D:P(A;;GA;;;BA)(A;;GA;;;SY)";

struct Mutex(HANDLE);

impl Mutex {
    /// Needs the namespace to be entered.
    fn open() -> io::Result<Self> {
        let name = wide(OsStr::new(&format!("{LOCK_NAMESPACE}\\lock")))?;
        let descriptor = Descriptor::from_sddl(LOCK_ACCESS)?;
        // SAFETY: the name and the descriptor outlive the call
        let mutex = unsafe { CreateMutexW(&descriptor.attributes(), 0, name.as_ptr()) };
        if mutex.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(mutex))
    }
}

impl Drop for Mutex {
    fn drop(&mut self) {
        // SAFETY: the handle is valid, and releasing a mutex that this thread does not hold only
        // fails
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

/// What a function returned in a buffer that it allocated.
struct Buffer(*mut u8);

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: allocated by the network management functions, or null, and freed once
        unsafe { NetApiBufferFree(self.0.cast()) };
    }
}

pub(crate) fn user(name: &str) -> io::Result<Option<User>> {
    let name = wide(OsStr::new(name))?;
    let mut buffer = Buffer(null_mut());
    // SAFETY: the name is NUL-terminated, and the buffer receives the result
    match unsafe { NetUserGetInfo(null(), name.as_ptr(), 23, &mut buffer.0) } {
        USER_NOT_FOUND => return Ok(None),
        code => check(code)?,
    }
    // SAFETY: level 23 stands for this structure, whose pointers are valid while the buffer is
    unsafe {
        let info = &*buffer.0.cast::<USER_INFO_23>();
        Ok(Some(User {
            sid: Sid::from_raw(info.usri23_user_sid)?,
            full_name: text(info.usri23_full_name),
        }))
    }
}

/// The local groups that list the user.
pub(crate) fn groups_of(user: &str) -> io::Result<Vec<String>> {
    let user = wide(OsStr::new(user))?;
    let mut buffer = Buffer(null_mut());
    let (mut count, mut total) = (0, 0);
    // SAFETY: the name is NUL-terminated, and the buffer and the counts receive the result
    check(unsafe {
        NetUserGetLocalGroups(
            null(),
            user.as_ptr(),
            0,
            0,
            &mut buffer.0,
            MAX_PREFERRED_LENGTH,
            &mut count,
            &mut total,
        )
    })?;
    let groups = buffer.0.cast::<LOCALGROUP_USERS_INFO_0>();
    Ok((0..count as usize)
        // SAFETY: the call returned `count` structures with NUL-terminated names
        .map(|index| unsafe { text((*groups.add(index)).lgrui0_name) })
        .collect())
}

/// The name of the local group `name`, spelled as Windows does.
pub(crate) fn group(name: &str) -> io::Result<Option<String>> {
    let name = wide(OsStr::new(name))?;
    let mut buffer = Buffer(null_mut());
    // SAFETY: the name is NUL-terminated, and the buffer receives the result
    match unsafe { NetLocalGroupGetInfo(null(), name.as_ptr(), 0, &mut buffer.0) } {
        GROUP_NOT_FOUND | ERROR_NO_SUCH_ALIAS => return Ok(None),
        code => check(code)?,
    }
    // SAFETY: level 0 stands for this structure, whose name is NUL-terminated
    Ok(Some(unsafe {
        text((*buffer.0.cast::<LOCALGROUP_INFO_0>()).lgrpi0_name)
    }))
}

/// Create a user that is in no group. Nobody knows its password: it is random, goes to Windows
/// from memory, and is not kept.
pub(crate) fn add_user(name: &str) -> io::Result<()> {
    let mut name = wide(OsStr::new(name))?;
    let mut password = Zeroizing::new(wide(OsStr::new(password().as_str()))?);
    // SAFETY: a structure of integers and pointers, for which zeros are valid
    let mut info: USER_INFO_1 = unsafe { std::mem::zeroed() };
    info.usri1_name = name.as_mut_ptr();
    info.usri1_password = password.as_mut_ptr();
    info.usri1_priv = USER_PRIV_USER;
    // An expired password would also keep the account from running anything.
    info.usri1_flags = UF_SCRIPT | UF_DONT_EXPIRE_PASSWD;
    // SAFETY: level 1 stands for this structure, whose strings outlive the call
    check(unsafe { NetUserAdd(null(), 1, (&raw const info).cast(), null_mut()) })
}

/// 256 random bits, with a character of each kind that a password policy can ask for. Such a
/// policy also refuses a password that contains the user's name, if that is longer than two
/// characters. The dots, which a name does not have, keep that from happening.
fn password() -> Zeroizing<String> {
    let bytes = Zeroizing::new(rand::random::<[u8; 32]>());
    let mut password = Zeroizing::new(String::with_capacity(128));
    password.push_str("Aa.1!");
    let digit = |value: u8| char::from(b"0123456789abcdef"[usize::from(value)]);
    for byte in bytes.iter() {
        password.extend(['.', digit(byte >> 4), digit(byte & 15)]);
    }
    password
}

pub(crate) fn set_full_name(user: &str, full_name: &str) -> io::Result<()> {
    let user = wide(OsStr::new(user))?;
    let mut full_name = wide(OsStr::new(full_name))?;
    let info = USER_INFO_1011 {
        usri1011_full_name: full_name.as_mut_ptr(),
    };
    // SAFETY: level 1011 stands for this structure, whose string outlives the call
    check(unsafe {
        NetUserSetInfo(
            null(),
            user.as_ptr(),
            1011,
            (&raw const info).cast(),
            null_mut(),
        )
    })
}

/// Remove the user. Its profile, with its files, stays.
pub(crate) fn remove_user(name: &str) -> io::Result<()> {
    let name = wide(OsStr::new(name))?;
    // SAFETY: the name is NUL-terminated
    check(unsafe { NetUserDel(null(), name.as_ptr()) })
}

pub(crate) fn add_group(name: &str) -> io::Result<()> {
    let mut name = wide(OsStr::new(name))?;
    let info = LOCALGROUP_INFO_0 {
        lgrpi0_name: name.as_mut_ptr(),
    };
    // SAFETY: level 0 stands for this structure, whose string outlives the call
    check(unsafe { NetLocalGroupAdd(null(), 0, (&raw const info).cast(), null_mut()) })
}

pub(crate) fn remove_group(name: &str) -> io::Result<()> {
    let name = wide(OsStr::new(name))?;
    // SAFETY: the name is NUL-terminated
    check(unsafe { NetLocalGroupDel(null(), name.as_ptr()) })
}

pub(crate) fn add_member(group: &str, user: &Sid) -> io::Result<()> {
    change_member(group, user, |group, member| {
        // SAFETY: the name is NUL-terminated, and level 0 stands for the one structure
        match unsafe { NetLocalGroupAddMembers(null(), group, 0, member, 1) } {
            ERROR_MEMBER_IN_ALIAS => Ok(()),
            code => check(code),
        }
    })
}

pub(crate) fn remove_member(group: &str, user: &Sid) -> io::Result<()> {
    change_member(group, user, |group, member| {
        // SAFETY: as for adding one
        match unsafe { NetLocalGroupDelMembers(null(), group, 0, member, 1) } {
            ERROR_MEMBER_NOT_IN_ALIAS => Ok(()),
            code => check(code),
        }
    })
}

fn change_member(
    group: &str,
    user: &Sid,
    change: impl FnOnce(*const u16, *const u8) -> io::Result<()>,
) -> io::Result<()> {
    let group = wide(OsStr::new(group))?;
    user.with_raw(|sid: PSID| {
        let member = LOCALGROUP_MEMBERS_INFO_0 { lgrmi0_sid: sid };
        change(group.as_ptr(), (&raw const member).cast())
    })
}

/// These functions return their error. Windows has no text for those of their own.
fn check(code: u32) -> io::Result<()> {
    let text = match code {
        SUCCESS => return Ok(()),
        USER_EXISTS => "a user with this name exists",
        GROUP_EXISTS => "a group with this name exists",
        USER_NOT_FOUND => "there is no such user",
        GROUP_NOT_FOUND => "there is no such group",
        PASSWORD_TOO_SHORT => "the password policy of this computer refuses a random password",
        _ => return Err(io::Error::from_raw_os_error(code as i32)),
    };
    Err(io::Error::other(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    // These only look at accounts that every Windows has.

    #[test]
    fn looks_up_users_and_groups() {
        let missing = "mise-no-such-acct";
        assert!(user(missing).unwrap().is_none());
        assert!(groups_of(missing).is_err());
        assert_eq!(group(missing).unwrap(), None);

        // Windows can have these in its own language.
        let administrators = Sid::lookup("S-1-5-32-544").unwrap().unwrap().name();
        assert_eq!(
            group(&administrators.to_uppercase()).unwrap().as_deref(),
            Some(administrators.as_str())
        );
        // A group is not a user.
        assert!(user(&administrators).unwrap().is_none());
    }

    #[test]
    fn only_one_process_holds_the_lock() {
        // Set for the second process, which this test starts: whether it gets the lock.
        const GETS_LOCK: &str = "MISE_TEST_GETS_ACCOUNTS_LOCK";
        if let Ok(expected) = std::env::var(GETS_LOCK) {
            let taken = Lock::take_within(0).map(drop).map_err(|error| error.kind());
            if expected == "true" {
                assert_eq!(taken, Ok(()));
            } else {
                assert_eq!(taken, Err(io::ErrorKind::TimedOut));
            }
            return;
        }
        // The lock itself changes nothing on the computer.
        if !crate::windows_security::is_elevated() {
            assert!(Lock::take_within(0).is_err());
            return;
        }
        let second_process = |gets_lock: bool| {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "windows_accounts::tests::only_one_process_holds_the_lock",
                ])
                .env(GETS_LOCK, gets_lock.to_string())
                .status()
                .unwrap();
            assert!(status.success());
        };
        let lock = Lock::take().unwrap();
        second_process(false);
        drop(lock);
        second_process(true);
    }

    #[test]
    fn passwords_are_long_and_differ() {
        let parts = password();
        let parts = parts.split('.').collect::<Vec<_>>();
        assert_eq!(parts.len(), 34);
        assert!(parts.iter().all(|part| part.len() == 2), "{parts:?}");
        assert_ne!(*password(), *password());
    }
}
