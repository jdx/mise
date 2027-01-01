//! A lock between the runs of mise on one computer, for changes that are not in a file.

use std::ffi::OsStr;
use std::io;

use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Threading::{
    AddSIDToBoundaryDescriptor, ClosePrivateNamespace, CreateBoundaryDescriptorW, CreateMutexW,
    CreatePrivateNamespaceW, DeleteBoundaryDescriptor, OpenPrivateNamespaceW, ReleaseMutex,
    WaitForSingleObject,
};

use crate::windows_security::{Descriptor, Sid, wide};

/// How long to wait for another run of mise that makes the same kind of change.
const LOCK_TIMEOUT_MS: u32 = 60_000;

/// Held by the one process of this computer that makes one kind of change.
pub(crate) struct Lock {
    // Closed in this order.
    mutex: Mutex,
    _namespace: Namespace,
}

impl Lock {
    /// Take the lock for `what`, such as "accounts". It needs administrator rights.
    pub(crate) fn take(what: &str) -> io::Result<Self> {
        Self::take_within(what, LOCK_TIMEOUT_MS)
    }

    fn take_within(what: &str, timeout_ms: u32) -> io::Result<Self> {
        let name = format!("mise-{what}");
        let lock = Self {
            _namespace: Namespace::enter(&name)?,
            mutex: Mutex::open(&name)?,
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

impl Namespace {
    fn enter(name: &str) -> io::Result<Self> {
        let name = wide(OsStr::new(name))?;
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
    fn open(namespace: &str) -> io::Result<Self> {
        let name = wide(OsStr::new(&format!("{namespace}\\lock")))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_process_holds_the_lock() {
        // Set for the second process, which this test starts: whether it gets the lock.
        const GETS_LOCK: &str = "MISE_TEST_GETS_LOCK";
        if let Ok(expected) = std::env::var(GETS_LOCK) {
            let taken = Lock::take_within("test", 0)
                .map(drop)
                .map_err(|error| error.kind());
            if expected == "true" {
                assert_eq!(taken, Ok(()));
            } else {
                assert_eq!(taken, Err(io::ErrorKind::TimedOut));
            }
            return;
        }
        // The lock itself changes nothing on the computer.
        if !crate::windows_security::is_elevated() {
            assert!(Lock::take_within("test", 0).is_err());
            return;
        }
        let second_process = |gets_lock: bool| {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "windows_lock::tests::only_one_process_holds_the_lock",
                ])
                .env(GETS_LOCK, gets_lock.to_string())
                .status()
                .unwrap();
            assert!(status.success());
        };
        let lock = Lock::take("test").unwrap();
        second_process(false);
        drop(lock);
        second_process(true);
    }
}
