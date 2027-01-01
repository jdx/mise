//! The computer name and time zone of Windows, for `[bootstrap.settings.host]`.

use std::ffi::OsStr;
use std::io;
use std::ptr::null_mut;

use jdx_err::{Result, bail, err};
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
use windows_sys::Win32::NetworkManagement::NetManagement::{
    NetApiBufferFree, NetGetJoinInformation, NetSetupDomainName,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::System::SystemInformation::{
    ComputerNamePhysicalDnsHostname, SetComputerNameExW,
};
use windows_sys::Win32::System::Time::{
    DYNAMIC_TIME_ZONE_INFORMATION, EnumDynamicTimeZoneInformation, GetDynamicTimeZoneInformation,
    SetDynamicTimeZoneInformation, TIME_ZONE_ID_INVALID,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SendNotifyMessageW, WM_TIMECHANGE,
};

use crate::host_settings::KeyState;
use crate::windows_security::{ELEVATION_HINT, check, is_elevated, text, wide, with_privilege};

/// The name that the computer has, or will have once it restarts.
pub(crate) fn configured_hostname() -> io::Result<String> {
    tcpip_parameter("NV Hostname")
}

pub(crate) fn hostname_status(desired: &str) -> Result<(String, KeyState)> {
    let configured =
        configured_hostname().map_err(|error| err!("cannot read the computer name: {error}"))?;
    let running = tcpip_parameter("Hostname").unwrap_or_else(|_| configured.clone());
    let pending = !running.eq_ignore_ascii_case(&configured);
    if pending {
        warn_restart(&configured);
    }
    let current = if pending {
        format!("{configured} (still {running} until a restart)")
    } else {
        configured.clone()
    };
    // Names of computers do not depend on the case.
    if configured.eq_ignore_ascii_case(desired) {
        return Ok((current, KeyState::Set));
    }
    let state = match refusal(desired, &in_domain()?) {
        Some(reason) => KeyState::Unknown(reason),
        None => KeyState::Differs,
    };
    Ok((current, state))
}

/// Why mise cannot give the computer this name.
fn refusal(desired: &str, domain: &Option<String>) -> Option<String> {
    if desired.contains('.') {
        return Some(
            "a computer name on Windows has no dots; use only the first part of it".to_string(),
        );
    }
    if desired.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some("a computer name on Windows cannot be only digits".to_string());
    }
    // The domain has an account with the old name, which takes its administrator to rename.
    domain
        .as_ref()
        .map(|domain| format!("this computer is in the domain {domain}; rename it there"))
}

fn warn_restart(name: &str) {
    warn_once!("host: restart the computer to start using the name {name}");
}

pub(crate) fn set_hostname(hostname: &str) -> Result<()> {
    require_elevation("computer name")?;
    if let Some(reason) = refusal(hostname, &in_domain()?) {
        bail!("{reason}");
    }
    let name = wide(OsStr::new(hostname))?;
    // SAFETY: the name is NUL-terminated
    check(unsafe { SetComputerNameExW(ComputerNamePhysicalDnsHostname, name.as_ptr()) })
        .map_err(|error| err!("cannot set the computer name to {hostname}: {error}"))?;
    let running = tcpip_parameter("Hostname").unwrap_or_default();
    if !running.eq_ignore_ascii_case(hostname) {
        warn_restart(hostname);
    }
    Ok(())
}

fn require_elevation(what: &str) -> Result<()> {
    if !is_elevated() {
        bail!("cannot change the {what}: {ELEVATION_HINT}");
    }
    Ok(())
}

/// A value of the network settings, which hold the running name and the one after a restart.
fn tcpip_parameter(name: &str) -> io::Result<String> {
    let key = wide(OsStr::new(
        r"SYSTEM\CurrentControlSet\Services\Tcpip\Parameters",
    ))?;
    let name = wide(OsStr::new(name))?;
    let mut buffer = [0u16; 256];
    let mut size = size_of_val(&buffer) as u32;
    // SAFETY: the names are NUL-terminated, and the buffer has the given size in bytes
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let value = until_nul(&buffer);
    if value.is_empty() {
        return Err(io::Error::from_raw_os_error(ERROR_FILE_NOT_FOUND as i32));
    }
    Ok(value)
}

/// The domain that the computer is in.
fn in_domain() -> Result<Option<String>> {
    let mut name = null_mut();
    let mut status = 0;
    // SAFETY: both results are valid to write to; no server means this computer
    let error = unsafe { NetGetJoinInformation(std::ptr::null(), &mut name, &mut status) };
    if error != 0 {
        bail!(
            "cannot read whether the computer is in a domain: {}",
            io::Error::from_raw_os_error(error as i32)
        );
    }
    if name.is_null() {
        return Ok(None);
    }
    // SAFETY: Windows returned a NUL-terminated string, which is freed once, after the copy
    let domain = unsafe {
        let domain = text(name);
        NetApiBufferFree(name.cast());
        domain
    };
    Ok((status == NetSetupDomainName).then_some(domain))
}

pub(crate) fn timezone_status(desired: &str) -> Result<(String, KeyState)> {
    let mut current = DYNAMIC_TIME_ZONE_INFORMATION::default();
    // SAFETY: the structure is valid to write to
    if unsafe { GetDynamicTimeZoneInformation(&mut current) } == TIME_ZONE_ID_INVALID {
        bail!("cannot read the time zone: {}", io::Error::last_os_error());
    }
    let Some(name) = windows_zone(desired)? else {
        return Ok((
            until_nul(&current.TimeZoneKeyName),
            KeyState::Unknown(format!(
                "Windows has no time zone for {desired}; check the name"
            )),
        ));
    };
    compare_timezone(&current, &name, || find_zone(&name))
}

/// Compare the time zone of the computer with the one that has this name on Windows.
fn compare_timezone(
    current: &DYNAMIC_TIME_ZONE_INFORMATION,
    desired: &str,
    rules: impl FnOnce() -> Result<DYNAMIC_TIME_ZONE_INFORMATION>,
) -> Result<(String, KeyState)> {
    let name = until_nul(&current.TimeZoneKeyName);
    if !name.eq_ignore_ascii_case(desired) {
        return Ok((name, KeyState::Differs));
    }
    // With this off, the clock stays on standard time. A zone without a change has no month.
    if current.DynamicDaylightTimeDisabled != 0 && rules()?.DaylightDate.wMonth != 0 {
        return Ok((
            format!("{name} (daylight saving is off)"),
            KeyState::Differs,
        ));
    }
    Ok((name, KeyState::Set))
}

pub(crate) fn set_timezone(timezone: &str) -> Result<()> {
    require_elevation("time zone")?;
    let Some(name) = windows_zone(timezone)? else {
        bail!("Windows has no time zone for {timezone}; check the name");
    };
    let mut zone = find_zone(&name)?;
    zone.DynamicDaylightTimeDisabled = 0;
    with_privilege("SeTimeZonePrivilege", || {
        // SAFETY: a structure that Windows filled
        check(unsafe { SetDynamicTimeZoneInformation(&zone) })
    })
    .map_err(|error| err!("cannot set the time zone to {name}: {error}"))?;
    // Windows leaves it to the caller to tell the running programs, which mise does not wait for.
    // SAFETY: the message has no data
    if unsafe { SendNotifyMessageW(HWND_BROADCAST, WM_TIMECHANGE, 0, 0) } == 0 {
        debug!(
            "cannot tell running programs about the time zone: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

/// The rules of a zone, by the name that Windows gives it, such as "W. Europe Standard Time".
fn find_zone(name: &str) -> Result<DYNAMIC_TIME_ZONE_INFORMATION> {
    for index in 0.. {
        let mut zone = DYNAMIC_TIME_ZONE_INFORMATION::default();
        // SAFETY: the structure is valid to write to
        match unsafe { EnumDynamicTimeZoneInformation(index, &mut zone) } {
            ERROR_SUCCESS if until_nul(&zone.TimeZoneKeyName).eq_ignore_ascii_case(name) => {
                return Ok(zone);
            }
            ERROR_SUCCESS => {}
            ERROR_NO_MORE_ITEMS => break,
            error => bail!(
                "cannot list the time zones: {}",
                io::Error::from_raw_os_error(error as i32)
            ),
        }
    }
    bail!("this Windows does not have the time zone {name}")
}

/// What Windows calls an IANA zone. Several zones can have one name there.
fn windows_zone(zone: &str) -> Result<Option<String>> {
    type WindowsZone = unsafe extern "C" fn(*const u16, i32, *mut u16, i32, *mut i32) -> i32;

    // Windows comes with ICU since Windows 10 1703. Loading it here instead of linking to it
    // keeps mise working without it.
    let library = wide(OsStr::new("icuin.dll"))?;
    // SAFETY: the name is NUL-terminated, and only the system directory is searched
    let library =
        unsafe { LoadLibraryExW(library.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if library.is_null() {
        bail!(
            "cannot load icuin.dll, which knows the time zones: {}",
            io::Error::last_os_error()
        );
    }
    // SAFETY: the library stays loaded, and the name is NUL-terminated
    let function = unsafe { GetProcAddress(library, c"ucal_getWindowsTimeZoneID".as_ptr().cast()) };
    let Some(function) = function else {
        bail!("icuin.dll cannot translate time zones");
    };
    // SAFETY: this is the documented signature
    let function = unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, WindowsZone>(function)
    };
    let id = zone.encode_utf16().collect::<Vec<_>>();
    let mut name = [0u16; 128];
    let mut status = 0;
    // SAFETY: both buffers have the given lengths
    let length = unsafe {
        function(
            id.as_ptr(),
            id.len() as i32,
            name.as_mut_ptr(),
            name.len() as i32,
            &mut status,
        )
    };
    // Above zero is an error, below is only a warning.
    if status > 0 {
        bail!("cannot translate the time zone {zone}: ICU error {status}");
    }
    Ok((length > 0).then(|| until_nul(&name)))
}

fn until_nul(text: &[u16]) -> String {
    let end = text
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(text.len());
    String::from_utf16_lossy(&text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    // These only look at the computer.

    #[test]
    fn reads_the_name_of_this_computer() {
        let name = configured_hostname().unwrap();
        for spelling in [name.to_lowercase(), name.to_uppercase()] {
            assert_eq!(hostname_status(&spelling).unwrap().1, KeyState::Set);
        }
    }

    #[test]
    fn refuses_names_that_windows_does_not_take() {
        assert_eq!(refusal("web-1", &None), None);
        assert!(
            refusal("web-1.example.com", &None)
                .unwrap()
                .contains("dots")
        );
        assert!(refusal("123", &None).unwrap().contains("digits"));
        let domain = Some("EXAMPLE".to_string());
        assert!(refusal("web-1", &domain).unwrap().contains("EXAMPLE"));
    }

    #[test]
    fn translates_time_zones() {
        for (zone, expected) in [
            ("UTC", Some("UTC")),
            ("Etc/UTC", Some("UTC")),
            ("Europe/Berlin", Some("W. Europe Standard Time")),
            ("America/Chicago", Some("Central Standard Time")),
            ("Mise/Nowhere", None),
        ] {
            assert_eq!(windows_zone(zone).unwrap().as_deref(), expected, "{zone}");
            if let Some(name) = expected {
                assert_eq!(until_nul(&find_zone(name).unwrap().TimeZoneKeyName), name);
            }
        }
        assert!(find_zone("Nowhere").is_err());
    }

    #[test]
    fn compares_the_time_zone() {
        let (current, state) = timezone_status("Mise/Nowhere").unwrap();
        assert!(!current.is_empty());
        assert!(matches!(state, KeyState::Unknown(_)));
        let set = ["Pacific/Kiritimati", "UTC"]
            .into_iter()
            .filter(|zone| timezone_status(zone).unwrap().1 == KeyState::Set);
        assert!(set.count() <= 1);
    }

    #[test]
    fn notices_that_daylight_saving_is_off() {
        for (name, off) in [("W. Europe Standard Time", true), ("UTC", false)] {
            let mut zone = find_zone(name).unwrap();
            let state = |zone: &_| compare_timezone(zone, name, || find_zone(name)).unwrap().1;
            assert_eq!(state(&zone), KeyState::Set);
            zone.DynamicDaylightTimeDisabled = 1;
            assert_eq!(state(&zone) == KeyState::Differs, off, "{name}");
        }
    }
}
