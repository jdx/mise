//! Windows process helpers for launches `std::process::Command` cannot express.
//!
//! libuv stores its CRT file-descriptor table in `STARTUPINFO.lpReserved2`. The normal
//! `std::process::Command` path constructs a new `STARTUPINFO`, which is right for ordinary
//! launches but loses an inherited Node.js IPC descriptor on a shim dispatch.
//!
//! `Command` also starts the child's command line with the program exactly as given. For a
//! program mise resolved, that is its full path, which can push a line that fit for mise's caller
//! over the Windows limit. [`status_as`] starts the same file under a shorter first word.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, BorrowedHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::process::ExitStatus;
use std::ptr;
use std::slice;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_FILENAME_EXCED_RANGE, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
    SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, GetExitCodeProcess, GetStartupInfoW, INFINITE, PROCESS_INFORMATION,
    STARTF_USESTDHANDLES, STARTUPINFOW, WaitForSingleObject,
};

unsafe extern "C" {
    #[link_name = "_close"]
    fn crt_close(fd: i32) -> i32;
}

/// Stop this process's own standard handles from being inherited by the children it starts next.
///
/// `std::process::Command` always passes `bInheritHandles = TRUE`, and the standard handles of a
/// process that was started with redirected output are inheritable. A child therefore receives
/// the real pipe twice: once in its standard slot (a duplicate `Command` makes) and once as the
/// stray original. The child knows its slot and can keep it to itself, but nothing tells it about
/// the stray, so a process the child starts detached with `stdio: 'ignore'` inherits it and holds
/// the caller's pipe open until it exits (#15582). `Command` still hands the child its standard
/// streams after this, since it duplicates them for the child instead of reusing these handles.
/// Call this just before launching the command mise exists to run, never before a launch that
/// forwards the parent's handles itself.
pub fn disinherit_std_handles() {
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: `GetStdHandle` has no preconditions, and clearing the flag on a handle we may
        // not own at worst fails, which is ignored.
        unsafe {
            let handle = GetStdHandle(id);
            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

const CRT_FOPEN: u8 = 0x01;
const CRT_FPIPE: u8 = 0x08;

struct InheritedNodeIpc {
    fd: i32,
}

/// Whether Node passed a usable IPC descriptor in the inherited CRT table.
///
/// libuv supplies a CRT table for every Node child, not just for IPC. Node identifies its IPC
/// entry separately with `NODE_CHANNEL_FD`, so checking both avoids replacing normal process
/// launching for ordinary Node spawns.
pub fn has_inherited_node_ipc() -> bool {
    inherited_node_ipc_fd().is_some()
}

fn inherited_node_ipc_fd() -> Option<i32> {
    inherited_node_ipc().map(|ipc| ipc.fd)
}

fn inherited_node_ipc() -> Option<InheritedNodeIpc> {
    let fd =
        std::env::var_os("NODE_CHANNEL_FD").and_then(|fd| fd.to_str()?.parse::<usize>().ok())?;
    unsafe {
        let mut startup_info: STARTUPINFOW = std::mem::zeroed();
        GetStartupInfoW(&mut startup_info);
        if startup_info.lpReserved2.is_null() {
            return None;
        }

        // libuv's table is: u32 count, `count` CRT flags, then `count` HANDLEs. The handle
        // entries use the parent process's pointer width, which may differ from mise's.
        // Validate every length against cbReserved2 before reading its IPC entry.
        let table = slice::from_raw_parts(
            startup_info.lpReserved2,
            usize::from(startup_info.cbReserved2),
        );
        inherited_node_ipc_fd_from_table(table, fd).map(|fd| InheritedNodeIpc { fd })
    }
}

fn inherited_node_ipc_fd_from_table(table: &[u8], fd: usize) -> Option<i32> {
    let count = usize::try_from(u32::from_ne_bytes(table.get(..4)?.try_into().ok()?)).ok()?;
    if count > 256 || fd >= count {
        return None;
    }
    let handle_width = crt_handle_width(table, count)?;

    let flags = table[4 + fd];
    if flags & (CRT_FOPEN | CRT_FPIPE) != (CRT_FOPEN | CRT_FPIPE) {
        return None;
    }
    let handle_offset = 4 + count + fd.checked_mul(handle_width)?;
    let handle = table.get(handle_offset..handle_offset + handle_width)?;
    let valid_handle = match handle_width {
        4 => {
            let handle = u32::from_ne_bytes(handle.try_into().ok()?);
            handle != 0 && handle != u32::MAX
        }
        8 => {
            let handle = u64::from_ne_bytes(handle.try_into().ok()?);
            handle != 0 && handle != u64::MAX
        }
        _ => unreachable!(),
    };
    if valid_handle {
        i32::try_from(fd).ok()
    } else {
        None
    }
}

fn crt_handle_width(table: &[u8], count: usize) -> Option<usize> {
    let handles_start = 4usize.checked_add(count)?;
    let handle_bytes = table.len().checked_sub(handles_start)?;
    let width = handle_bytes.checked_div(count)?;
    if !matches!(width, 4 | 8) || handle_bytes != count.checked_mul(width)? {
        return None;
    }
    Some(width)
}

/// Run a command while retaining the caller's `STARTUPINFO`, including libuv's CRT descriptor
/// table. Call this only when [`has_inherited_node_ipc`] is true; regular commands should keep
/// using the standard process runner.
///
/// `argv0` is the first word of the child's command line: `program` itself, or a shorter name for
/// it once [`is_command_line_too_long`] says the line did not fit (see [`status_as`]). A launch
/// that fails leaves the IPC descriptor open, so it can be tried again.
pub fn status_with_inherited_node_ipc(
    program: &OsStr,
    argv0: &OsStr,
    args: &[OsString],
) -> io::Result<ExitStatus> {
    let mut command_line = command_line(argv0, args)?;
    command_line.push(0);
    let mut application_name = wide_nul(program)?;
    let ipc = inherited_node_ipc();

    unsafe {
        let mut startup_info: STARTUPINFOW = std::mem::zeroed();
        GetStartupInfoW(&mut startup_info);
        let mut process_info: PROCESS_INFORMATION = std::mem::zeroed();
        if CreateProcessW(
            application_name.as_mut_ptr(),
            command_line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            1,
            0,
            ptr::null(),
            ptr::null(),
            &startup_info,
            &mut process_info,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }

        // The child now has its own inherited copy. Close through the CRT descriptor table, not
        // directly through CloseHandle: FOPEN means the CRT owns this handle and must retire its
        // entry too. A failed close is unexpected after validation. Keep waiting for the spawned
        // process before surfacing it: returning early would report a launch failure while the
        // child (and its inherited authority) continued unsupervised.
        let cleanup_error = if let Some(ipc) = ipc
            && crt_close(ipc.fd) == -1
        {
            Some(io::Error::last_os_error())
        } else {
            None
        };
        // The process handle remains needed for the wait. The primary thread does not.
        let _ = CloseHandle(process_info.hThread);
        let status = wait_for_exit(process_info.hProcess)?;
        match cleanup_error {
            Some(err) => Err(err),
            None => Ok(status),
        }
    }
}

/// Whether a launch failed because Windows refused the length of what it was asked to start.
///
/// `CreateProcessW` reports a command line over 32,767 characters as
/// `ERROR_FILENAME_EXCED_RANGE` (os error 206, "The filename or extension is too long").
pub fn is_command_line_too_long(err: &io::Error) -> bool {
    err.raw_os_error() == Some(ERROR_FILENAME_EXCED_RANGE as i32)
}

/// Run the file `program` with `argv0` as the first word of its command line, the way a shell
/// runs a program it found on `PATH`: the line names the program as the caller typed it.
///
/// `std::process::Command` cannot do this: its line starts with the program as given, so running
/// a resolved path makes the tool's line longer than the one mise received by the length of the
/// tool's directory. Callers fill the line on purpose. cargo passes a `rustc-wrapper` its whole
/// argument list and switches to an `@argfile` only once Windows refuses to start the wrapper, so
/// a line cargo had just started a mise shim with was then too long for the tool behind the shim.
///
/// This is the retry for a launch [`is_command_line_too_long`] rejected, not the normal runner:
/// the tool sees `argv0` where it otherwise sees its own path. The child gets its standard
/// streams the way `Command::status` passes them, as inheritable copies named in `STARTUPINFO`,
/// so it works after [`disinherit_std_handles`]. Not for batch files, which `Command` runs
/// through `cmd.exe` with escaping of its own.
pub fn status_as(program: &OsStr, argv0: &OsStr, args: &[OsString]) -> io::Result<ExitStatus> {
    let mut command_line = command_line(argv0, args)?;
    command_line.push(0);
    let mut application_name = wide_nul(program)?;
    let stdio = [
        inheritable_std_handle(STD_INPUT_HANDLE)?,
        inheritable_std_handle(STD_OUTPUT_HANDLE)?,
        inheritable_std_handle(STD_ERROR_HANDLE)?,
    ];
    // A stream this process does not have stays null, as `Command` leaves it.
    let [stdin, stdout, stderr] = stdio.each_ref().map(|handle| {
        handle
            .as_ref()
            .map_or(ptr::null_mut(), |h| h.as_raw_handle())
    });

    // SAFETY: both strings are NUL-terminated and outlive the call, `startup_info` names handles
    // `stdio` keeps open across it, and the process handle is closed by `wait_for_exit`.
    unsafe {
        let mut startup_info: STARTUPINFOW = std::mem::zeroed();
        startup_info.cb = size_of::<STARTUPINFOW>() as u32;
        startup_info.dwFlags = STARTF_USESTDHANDLES;
        startup_info.hStdInput = stdin;
        startup_info.hStdOutput = stdout;
        startup_info.hStdError = stderr;
        let mut process_info: PROCESS_INFORMATION = std::mem::zeroed();
        if CreateProcessW(
            application_name.as_mut_ptr(),
            command_line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            1,
            0,
            ptr::null(),
            ptr::null(),
            &startup_info,
            &mut process_info,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        // The child has its own copies now. Holding these through the wait would keep a pipe
        // the child closed open for whoever reads it.
        drop(stdio);
        let _ = CloseHandle(process_info.hThread);
        wait_for_exit(process_info.hProcess)
    }
}

/// An inheritable copy of one of this process's standard handles, or `None` if it has none.
fn inheritable_std_handle(id: u32) -> io::Result<Option<OwnedHandle>> {
    // SAFETY: `GetStdHandle` has no preconditions.
    let handle = unsafe { GetStdHandle(id) };
    // `INVALID_HANDLE_VALUE` is also the pseudo-handle of the current process, which would
    // duplicate into a real process handle.
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Ok(None);
    }
    // SAFETY: mise never closes its standard handles, so this one is open for the borrow.
    let copy = unsafe { BorrowedHandle::borrow_raw(handle) }.try_clone_to_owned()?;
    // SAFETY: `copy` is a handle this function owns.
    if unsafe {
        SetHandleInformation(
            copy.as_raw_handle(),
            HANDLE_FLAG_INHERIT,
            HANDLE_FLAG_INHERIT,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(copy))
}

/// Wait for a started process and take its exit code.
///
/// # Safety
///
/// `process` must be a process handle the caller owns. It is closed before this returns.
unsafe fn wait_for_exit(process: HANDLE) -> io::Result<ExitStatus> {
    // SAFETY: `process` is a live process handle, per this function's contract.
    unsafe {
        let mut code = 0;
        let result = if WaitForSingleObject(process, INFINITE) != WAIT_OBJECT_0
            || GetExitCodeProcess(process, &mut code) == 0
        {
            Err(io::Error::last_os_error())
        } else {
            Ok(ExitStatus::from_raw(code))
        };
        let _ = CloseHandle(process);
        result
    }
}

fn wide_nul(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide: Vec<_> = value.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "command arguments may not contain NUL bytes",
        ));
    }
    wide.push(0);
    Ok(wide)
}

fn command_line(argv0: &OsStr, args: &[OsString]) -> io::Result<Vec<u16>> {
    let mut command = Vec::new();
    // This is the same argv0 spelling std uses. Windows paths cannot contain `"`.
    command.push('"' as u16);
    append_wide(&mut command, argv0)?;
    command.push('"' as u16);
    for arg in args {
        command.push(' ' as u16);
        append_argument(&mut command, arg)?;
    }
    Ok(command)
}

fn append_wide(command: &mut Vec<u16>, value: &OsStr) -> io::Result<()> {
    let wide: Vec<_> = value.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "command arguments may not contain NUL bytes",
        ));
    }
    command.extend(wide);
    Ok(())
}

/// Quote an argument with the MSVCRT rules used by `std::process::Command`.
fn append_argument(command: &mut Vec<u16>, value: &OsStr) -> io::Result<()> {
    let wide: Vec<_> = value.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "command arguments may not contain NUL bytes",
        ));
    }
    let quoted = wide.is_empty()
        || wide
            .iter()
            .any(|unit| *unit == u16::from(b' ') || *unit == u16::from(b'\t'));
    if quoted {
        command.push('"' as u16);
    }

    let mut backslashes = 0;
    for unit in wide {
        if unit == b'\\' as u16 {
            backslashes += 1;
        } else {
            if unit == b'"' as u16 {
                command.extend(std::iter::repeat_n(b'\\' as u16, backslashes + 1));
            }
            backslashes = 0;
        }
        command.push(unit);
    }
    if quoted {
        command.extend(std::iter::repeat_n(b'\\' as u16, backslashes));
        command.push('"' as u16);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};

    use super::{
        CRT_FOPEN, CRT_FPIPE, command_line, crt_handle_width, inherited_node_ipc_fd_from_table,
        is_command_line_too_long,
    };

    #[test]
    fn command_line_starts_with_argv0_not_the_program_path() {
        let args = [OsString::from("-c"), OsString::from("a b")];
        let line = command_line(OsStr::new("sccache"), &args).unwrap();
        assert_eq!(String::from_utf16(&line).unwrap(), r#""sccache" -c "a b""#);
    }

    #[test]
    fn recognizes_the_error_for_a_line_over_the_limit() {
        assert!(is_command_line_too_long(
            &std::io::Error::from_raw_os_error(206)
        ));
        assert!(!is_command_line_too_long(
            &std::io::Error::from_raw_os_error(2)
        ));
    }

    #[test]
    fn detects_parent_crt_handle_width() {
        let count = 3;
        for width in [4, 8] {
            let table = vec![0; 4 + count + count * width];
            assert_eq!(crt_handle_width(&table, count), Some(width));
        }
    }

    #[test]
    fn accepts_valid_ipc_from_either_parent_handle_width() {
        let count = 3;
        let fd = 2;
        for width in [4, 8] {
            let mut table = vec![0; 4 + count + count * width];
            table[..4].copy_from_slice(&(count as u32).to_ne_bytes());
            table[4 + fd] = CRT_FOPEN | CRT_FPIPE;
            let handle = 4 + count + fd * width;
            table[handle..handle + width].copy_from_slice(&1u64.to_ne_bytes()[..width]);
            assert_eq!(
                inherited_node_ipc_fd_from_table(&table, fd),
                Some(fd as i32)
            );
        }
    }
}
