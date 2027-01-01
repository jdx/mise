//! The part of the Windows Service Control Manager that `[bootstrap.services]` uses: looking at
//! existing services, and starting, stopping, and setting how they start.

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use jdx_err::{Context, Result, bail};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_NAME, ERROR_MORE_DATA, ERROR_SERVICE_ALREADY_RUNNING,
    ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_NOT_ACTIVE, ERROR_SERVICE_SPECIFIC_ERROR,
};
use windows_sys::Win32::System::Services::*;

use crate::windows_security::check;

/// How long a service may take to start or stop without telling Windows that it makes progress,
/// unless it asks for longer. systemd gives a unit as long.
const TIMEOUT: Duration = Duration::from_secs(90);

const POLL: Duration = Duration::from_millis(100);

/// The rights that looking at a service takes. Every user has them, for most services.
pub(crate) const LOOK: u32 =
    SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG | SERVICE_ENUMERATE_DEPENDENTS;

/// How Windows starts a service.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StartType {
    Automatic,
    Manual,
    Disabled,
}

impl StartType {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::Manual => "manual",
            Self::Disabled => "disabled",
        }
    }

    fn code(self) -> u32 {
        match self {
            Self::Automatic => SERVICE_AUTO_START,
            Self::Manual => SERVICE_DEMAND_START,
            Self::Disabled => SERVICE_DISABLED,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RunState {
    Running,
    Stopped,
    Paused,
    Starting,
    Stopping,
    Pausing,
    Resuming,
}

impl RunState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Paused => "paused",
            Self::Starting => "starting",
            Self::Stopping => "stopping",
            Self::Pausing => "pausing",
            Self::Resuming => "resuming",
        }
    }

    fn from_code(code: u32) -> Self {
        match code {
            SERVICE_RUNNING => Self::Running,
            SERVICE_PAUSED => Self::Paused,
            SERVICE_START_PENDING => Self::Starting,
            SERVICE_STOP_PENDING => Self::Stopping,
            SERVICE_PAUSE_PENDING => Self::Pausing,
            SERVICE_CONTINUE_PENDING => Self::Resuming,
            _ => Self::Stopped,
        }
    }

    fn is_settled(self) -> bool {
        matches!(self, Self::Running | Self::Stopped | Self::Paused)
    }
}

/// What a service is and does now.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Snapshot {
    pub(crate) state: RunState,
    pub(crate) start_type: StartType,
    /// Whether it takes a request to read its settings again.
    pub(crate) reloads: bool,
    /// A driver, which mise leaves alone.
    pub(crate) driver: bool,
    /// The running services that need this one, in the order to stop them.
    pub(crate) dependents: Vec<String>,
    /// Those of them that are disabled: once stopped, they do not start again.
    pub(crate) disabled_dependents: Vec<String>,
}

pub(crate) struct Manager(Handle);

pub(crate) struct Service {
    handle: Handle,
    name: String,
}

struct Handle(SC_HANDLE);

impl Handle {
    fn new(handle: SC_HANDLE) -> io::Result<Self> {
        if handle.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(handle))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is open, and nothing uses it after this
        unsafe { CloseServiceHandle(self.0) };
    }
}

pub(crate) fn is_missing(error: &io::Error) -> bool {
    is(error, ERROR_SERVICE_DOES_NOT_EXIST) || is(error, ERROR_INVALID_NAME)
}

pub(crate) fn is_denied(error: &io::Error) -> bool {
    is(error, ERROR_ACCESS_DENIED)
}

fn is(error: &io::Error, code: u32) -> bool {
    error.raw_os_error() == Some(code as i32)
}

impl Manager {
    pub(crate) fn open() -> io::Result<Self> {
        // SAFETY: no names stand for this computer and its only database
        Handle::new(unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT) }).map(Self)
    }

    pub(crate) fn service(&self, name: &str, access: u32) -> io::Result<Service> {
        let wide = wide(name);
        // SAFETY: the manager is open and the name is NUL-terminated
        let handle = Handle::new(unsafe { OpenServiceW(self.0.0, wide.as_ptr(), access) })?;
        Ok(Service {
            handle,
            name: name.to_string(),
        })
    }

    /// What the service is and does now.
    pub(crate) fn look(&self, name: &str) -> io::Result<Snapshot> {
        let mut snapshot = self.service(name, LOOK)?.snapshot()?;
        // One that may not be looked at may not be stopped either, which is found out later.
        snapshot.disabled_dependents = snapshot
            .dependents
            .iter()
            .filter(|name| {
                self.service(name, LOOK)
                    .and_then(|service| service.start_type())
                    .is_ok_and(|start_type| start_type == StartType::Disabled)
            })
            .cloned()
            .collect();
        Ok(snapshot)
    }

    /// The name of the service that Windows shows as `display_name`.
    pub(crate) fn name_of(&self, display_name: &str) -> Option<String> {
        let display_name = wide(display_name);
        // A service name has at most 256 characters.
        let mut name = [0u16; 257];
        let mut length = name.len() as u32;
        // SAFETY: the display name is NUL-terminated, and `length` is that of the buffer
        check(unsafe {
            GetServiceKeyNameW(
                self.0.0,
                display_name.as_ptr(),
                name.as_mut_ptr(),
                &mut length,
            )
        })
        .ok()?;
        name.get(..length as usize).map(String::from_utf16_lossy)
    }

    /// Whether this process may open the service with `access`. Windows checks that when a
    /// service is opened, so this changes nothing.
    pub(crate) fn allows(&self, name: &str, access: u32) -> io::Result<bool> {
        match self.service(name, access) {
            Ok(_) => Ok(true),
            Err(error) if is_denied(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Stop the service, after `dependents`, the running services that need it. Windows refuses
    /// when another one needs it by now. Returns those that were told to stop, in that order and
    /// with the service itself, also when one of them then did not stop.
    pub(crate) fn stop(
        &self,
        service: &Service,
        dependents: &[String],
    ) -> (Vec<String>, Result<()>) {
        let mut told = vec![];
        let mut stop = |service: &Service| {
            // Noted before the wait, which can fail for a service that stops later.
            if service.request_stop()? {
                told.push(service.name.clone());
            }
            service.wait_for(RunState::Stopped)
        };
        let result = dependents
            .iter()
            .try_for_each(|name| {
                let dependent = self
                    .service(name, LOOK | SERVICE_STOP)
                    .wrap_err_with(|| format!("failed to open service {name}"))?;
                stop(&dependent)
            })
            .and_then(|()| stop(service));
        (told, result)
    }

    /// Stop and start the service, and `dependents`, the running services that need it.
    pub(crate) fn restart(&self, service: &Service, dependents: &[String]) -> Result<()> {
        let (told, mut result) = self.stop(service, dependents);
        // Those that ran before run again, whatever failed.
        for name in told.iter().rev() {
            let started = self
                .service(name, LOOK | SERVICE_START)
                .wrap_err_with(|| format!("failed to open service {name}"))
                .and_then(|service| service.start())
                .wrap_err_with(|| {
                    format!("service {name} was stopped for a restart and did not start again")
                });
            match (started, &result) {
                (Err(error), Ok(())) => result = Err(error),
                (Err(error), Err(_)) => warn!("services: {error:#}"),
                (Ok(()), _) => {}
            }
        }
        // It had stopped by itself in the meantime.
        if result.is_ok() && !told.contains(&service.name) {
            result = service.start();
        }
        result
    }
}

impl Service {
    /// What [`Manager::look`] returns, without the start types of the dependents.
    fn snapshot(&self) -> io::Result<Snapshot> {
        let status = self.status()?;
        let state = RunState::from_code(status.dwCurrentState);
        Ok(Snapshot {
            state,
            start_type: self.start_type()?,
            reloads: status.dwControlsAccepted & SERVICE_ACCEPT_PARAMCHANGE != 0,
            driver: status.dwServiceType & SERVICE_DRIVER != 0,
            dependents: if state == RunState::Stopped {
                vec![]
            } else {
                self.active_dependents()?
            },
            disabled_dependents: vec![],
        })
    }

    fn start_type(&self) -> io::Result<StartType> {
        let mut size = 0;
        // SAFETY: an empty buffer only asks for the size
        unsafe { QueryServiceConfigW(self.handle.0, null_mut(), 0, &mut size) };
        // `u64` aligns the structure at the start.
        let mut buffer = vec![0u64; (size as usize).div_ceil(8).max(1)];
        let config = buffer.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
        // SAFETY: the buffer is aligned and has the size given
        check(unsafe {
            QueryServiceConfigW(
                self.handle.0,
                config,
                size_of_val(buffer.as_slice()) as u32,
                &mut size,
            )
        })?;
        // SAFETY: filled in by the call
        Ok(match unsafe { (*config).dwStartType } {
            SERVICE_DEMAND_START => StartType::Manual,
            SERVICE_DISABLED => StartType::Disabled,
            // Drivers have two more, for starting with Windows itself.
            _ => StartType::Automatic,
        })
    }

    pub(crate) fn set_start_type(&self, start_type: StartType) -> Result<()> {
        // SAFETY: the handle is open, and null and SERVICE_NO_CHANGE leave the rest as it is
        check(unsafe {
            ChangeServiceConfigW(
                self.handle.0,
                SERVICE_NO_CHANGE,
                start_type.code(),
                SERVICE_NO_CHANGE,
                null(),
                null(),
                null_mut(),
                null(),
                null(),
                null(),
                null(),
            )
        })
        .wrap_err_with(|| {
            format!(
                "failed to set the startup type of service {} to {}",
                self.name,
                start_type.as_str()
            )
        })
    }

    pub(crate) fn start(&self) -> Result<()> {
        self.settle()?;
        // SAFETY: the handle is open, and the service gets no arguments
        match check(unsafe { StartServiceW(self.handle.0, 0, null()) }) {
            Err(error) if !is(&error, ERROR_SERVICE_ALREADY_RUNNING) => {
                Err(error).wrap_err_with(|| format!("failed to start service {}", self.name))
            }
            _ => self.wait_for(RunState::Running),
        }
    }

    pub(crate) fn resume(&self) -> Result<()> {
        self.settle()?;
        self.control(SERVICE_CONTROL_CONTINUE)
            .wrap_err_with(|| format!("failed to resume service {}", self.name))?;
        self.wait_for(RunState::Running)
    }

    /// Let the running service read its settings again.
    pub(crate) fn reload(&self) -> Result<()> {
        self.settle()?;
        self.control(SERVICE_CONTROL_PARAMCHANGE)
            .wrap_err_with(|| format!("failed to reload service {}", self.name))
    }

    /// Tell the service to stop, without waiting for it. Whether it still ran.
    fn request_stop(&self) -> Result<bool> {
        self.settle()?;
        match self.control(SERVICE_CONTROL_STOP) {
            Err(error) if is(&error, ERROR_SERVICE_NOT_ACTIVE) => Ok(false),
            result => result
                .map(|()| true)
                .wrap_err_with(|| format!("failed to stop service {}", self.name)),
        }
    }

    fn control(&self, control: u32) -> io::Result<()> {
        // SAFETY: a plain structure of integers, for which zeros are valid
        let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is open and `status` receives the result
        check(unsafe { ControlService(self.handle.0, control, &mut status) })
    }

    fn status(&self) -> io::Result<SERVICE_STATUS_PROCESS> {
        // SAFETY: a plain structure of integers, for which zeros are valid
        let mut status: SERVICE_STATUS_PROCESS = unsafe { std::mem::zeroed() };
        let mut size = 0;
        // SAFETY: the buffer is the structure that this level of information fills in
        check(unsafe {
            QueryServiceStatusEx(
                self.handle.0,
                SC_STATUS_PROCESS_INFO,
                (&raw mut status).cast(),
                size_of::<SERVICE_STATUS_PROCESS>() as u32,
                &mut size,
            )
        })?;
        Ok(status)
    }

    /// The running services that need this one. Windows lists them in the order to stop them.
    fn active_dependents(&self) -> io::Result<Vec<String>> {
        let mut buffer: Vec<u64> = vec![];
        loop {
            let (mut size, mut count) = (0, 0);
            // SAFETY: the buffer is aligned and has the size given, which may be nothing
            let listed = check(unsafe {
                EnumDependentServicesW(
                    self.handle.0,
                    SERVICE_ACTIVE,
                    buffer.as_mut_ptr().cast(),
                    size_of_val(buffer.as_slice()) as u32,
                    &mut size,
                    &mut count,
                )
            });
            match listed {
                Err(error) if is(&error, ERROR_MORE_DATA) => {
                    // One may start in between, so there is room for more.
                    buffer = vec![0; (size as usize).div_ceil(8) + 64];
                }
                Err(error) => return Err(error),
                Ok(()) => {
                    let first = buffer.as_ptr().cast::<ENUM_SERVICE_STATUSW>();
                    return Ok((0..count as usize)
                        // SAFETY: the call filled in `count` structures, whose names are
                        // NUL-terminated and in the same buffer
                        .map(|index| unsafe { text((*first.add(index)).lpServiceName) })
                        .collect());
                }
            }
        }
    }

    /// Wait until the service is not between two states, in which it takes no request.
    fn settle(&self) -> Result<()> {
        self.wait(|state| state.is_settled(), "to settle").map(drop)
    }

    fn wait_for(&self, target: RunState) -> Result<()> {
        let goal = format!("to be {}", target.as_str());
        let status = self.wait(|state| state == target || state == RunState::Stopped, &goal)?;
        if RunState::from_code(status.dwCurrentState) == target {
            return Ok(());
        }
        let code = if status.dwWin32ExitCode == ERROR_SERVICE_SPECIFIC_ERROR {
            format!("its own error code {}", status.dwServiceSpecificExitCode)
        } else {
            io::Error::from_raw_os_error(status.dwWin32ExitCode as i32).to_string()
        };
        bail!("service {} stopped while it started: {code}", self.name)
    }

    /// Wait until `done`, for as long as the service makes progress.
    fn wait(&self, done: impl Fn(RunState) -> bool, goal: &str) -> Result<SERVICE_STATUS_PROCESS> {
        let mut progress = None;
        let mut since = Instant::now();
        loop {
            let status = self
                .status()
                .wrap_err_with(|| format!("failed to look at service {}", self.name))?;
            let state = RunState::from_code(status.dwCurrentState);
            if done(state) {
                return Ok(status);
            }
            let now = Some((status.dwCurrentState, status.dwCheckPoint));
            if progress != now {
                progress = now;
                since = Instant::now();
            }
            let limit = TIMEOUT.max(Duration::from_millis(status.dwWaitHint.into()));
            if since.elapsed() > limit {
                bail!(
                    "service {} is still {} after waiting {} seconds for it {goal}",
                    self.name,
                    state.as_str(),
                    limit.as_secs()
                );
            }
            std::thread::sleep(POLL);
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    OsStr::new(text).encode_wide().chain([0]).collect()
}

/// # Safety
///
/// `text` must point to a NUL-terminated string.
unsafe fn text(text: *const u16) -> String {
    let mut length = 0;
    // SAFETY: the caller promises a NUL, where this stops
    while unsafe { *text.add(length) } != 0 {
        length += 1;
    }
    // SAFETY: as many characters were read above
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length) })
}

#[cfg(test)]
mod tests {
    use super::*;

    // These only look at services that every Windows has.

    fn look(name: &str) -> Option<Snapshot> {
        match Manager::open().unwrap().service(name, LOOK) {
            Ok(_) => Some(Manager::open().unwrap().look(name).unwrap()),
            // Some services show themselves only to administrators and users at the console.
            Err(error) => {
                assert!(is_denied(&error) && !crate::windows_security::is_elevated());
                None
            }
        }
    }

    #[test]
    fn looks_at_a_service_and_what_needs_it() {
        let log = look("eventlog").expect("every user may look at it");
        assert_eq!(log.state, RunState::Running);
        assert_eq!(log.start_type, StartType::Automatic);
        assert!(!log.driver);
        if let Some(rpc) = look("RpcSs") {
            assert!(!rpc.dependents.is_empty());
        }
        if let Some(driver) = look("NTFS") {
            assert!(driver.driver);
        }
    }

    #[test]
    fn tells_missing_services() {
        let manager = Manager::open().unwrap();
        for name in ["mise-no-such-service", r"no\name"] {
            assert!(is_missing(&manager.service(name, LOOK).err().unwrap()));
        }
        assert_eq!(manager.name_of("mise no such service"), None);
        assert_eq!(
            manager.name_of("Windows Event Log").as_deref(),
            Some("EventLog")
        );
    }

    #[test]
    fn asks_for_rights_without_using_them() {
        let manager = Manager::open().unwrap();
        assert!(manager.allows("EventLog", LOOK).unwrap());
        assert_eq!(
            manager.allows("EventLog", SERVICE_CHANGE_CONFIG).unwrap(),
            crate::windows_security::is_elevated()
        );
        assert!(manager.allows("mise-no-such-service", LOOK).is_err());
    }
}
