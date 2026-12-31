//! Proves on macOS that nothing of a stopped build is left, also no process that detached
//! itself from the build's process group and from its parent.
//!
//! Such a process has nothing that names the build, but it can't leave the Seatbelt sandbox
//! that it was started in: every child is in it from its first moment, the kernel has no way
//! out, and a build may neither start programs of another user nor ask launchd to start one.
//! No sandbox of a build may read the folders in [READABLE]. Sandboxes of apps may, as Apple's
//! base profile allows it. So if every sandboxed process may read them, none is of a build.
//!
//! macOS has no public function that asks what the sandbox of another process allows. The one
//! here is what browsers use. So nothing is certain without it, and [Control] checks each
//! time that it still sees a process in a sandbox like that of a build.
use jdx_err::{Result, ensure, err};
use nix::libc;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::io;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

const READABLE: [&CStr; 3] = [
    c"/System/Library/Frameworks",
    c"/System/Library/Fonts",
    c"/usr/share",
];

/// `sandbox_check(pid, operation, type, ...)`: 0 if allowed, 1 if not, otherwise an error.
type SandboxCheck = unsafe extern "C" fn(libc::pid_t, *const c_char, c_int, ...) -> c_int;

/// The filter types of `sandbox_check`, and a flag so that a refusal isn't logged.
const FILTER_NONE: c_int = 0;
const FILTER_PATH: c_int = 1;

struct Seatbelt {
    check: SandboxCheck,
    no_report: c_int,
}

impl Seatbelt {
    fn find() -> Option<Self> {
        let find = |name: &CStr| {
            // SAFETY: the name is a C string, and looking it up runs no code of ours.
            let found = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
            (!found.is_null()).then_some(found)
        };
        let check = find(c"sandbox_check")?;
        let no_report = find(c"SANDBOX_CHECK_NO_REPORT")?;
        Some(Self {
            // SAFETY: the function has had this signature since OS X 10.7.
            check: unsafe { std::mem::transmute::<*mut c_void, SandboxCheck>(check) },
            // SAFETY: a constant int of the same library.
            no_report: unsafe { *no_report.cast::<c_int>() },
        })
    }

    /// Whether `pid` is in a sandbox like that of a build. An error if it can't be told, as
    /// for a process that has ended.
    fn is_builder(&self, pid: libc::pid_t) -> io::Result<bool> {
        let refused = |result: c_int| match result {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(io::Error::last_os_error()),
        };
        // SAFETY: without an operation there is no further argument.
        let sandboxed =
            unsafe { (self.check)(pid, std::ptr::null(), FILTER_NONE | self.no_report) };
        if !refused(sandboxed)? {
            return Ok(false);
        }
        for path in READABLE {
            // SAFETY: both are C strings, and this filter takes a path.
            let read = unsafe {
                (self.check)(
                    pid,
                    c"file-read-data".as_ptr(),
                    FILTER_PATH | self.no_report,
                    path.as_ptr(),
                )
            };
            if refused(read)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The processes in a sandbox like that of a build. `None` if one ended meanwhile that can
    /// have been one, as it can have started another one that is not in the list. Those in
    /// `ended` had ended before the list was made, but their parents don't ask for the result.
    /// They are passed over, and new ones are added for the next time.
    fn builders(&self, ended: &mut BTreeSet<Ended>) -> io::Result<Option<Vec<libc::pid_t>>> {
        let now = SystemTime::now();
        // First only what each is, which takes less than a millisecond, as on a busy computer
        // many end all the time.
        let mut processes = BTreeMap::new();
        for pid in all_processes()? {
            match started(pid)? {
                // Nothing is known about one that has ended by now, or that has the number of
                // one that ended.
                None => return Ok(None),
                Some(Started { time, .. }) if time.is_some_and(|time| time > now) => {
                    return Ok(None);
                }
                Some(process) => processes.insert(pid, process),
            };
        }
        let mut found = Vec::new();
        let (mut others, mut unknown) = (BTreeSet::new(), Vec::new());
        for (&pid, process) in &processes {
            let Some(time) = process.time else {
                others.insert(pid);
                continue;
            };
            if process.has_ended {
                if ended.insert((pid, time)) {
                    unknown.push(pid);
                }
                continue;
            }
            let is_builder = self.is_builder(pid);
            // The number can be that of another process by now.
            if started(pid)?.is_none_or(|now| now.time != process.time || now.has_ended) {
                unknown.push(pid);
            } else if is_builder? {
                found.push(pid);
            } else {
                others.insert(pid);
            }
        }
        // The parent of a process of a build is another one, this mise, or launchd if that one
        // has ended. This mise has none any more: `confirm_gone` waits for its builds first. So
        // one that another process started is none. It can be of a build of another mise, but
        // that one has a marker of its own.
        let is_known = |pid: &libc::pid_t| {
            let mut seen = BTreeSet::new();
            let mut parent = processes[pid].parent;
            while seen.insert(parent) {
                if parent <= 1 {
                    return false;
                }
                if others.contains(&parent) {
                    return true;
                }
                match processes.get(&parent) {
                    Some(process) => parent = process.parent,
                    None => return false,
                }
            }
            false
        };
        Ok(unknown.iter().all(is_known).then_some(found))
    }
}

/// The number of a process that ended, and when it started.
type Ended = (libc::pid_t, SystemTime);

/// What is known about a process.
struct Started {
    /// `None` for one of another user.
    time: Option<SystemTime>,
    parent: libc::pid_t,
    /// It is still listed until its parent asks for its result.
    has_ended: bool,
}

/// When `pid` started. `None` if there is no such process any more.
fn started(pid: libc::pid_t) -> io::Result<Option<Started>> {
    // SAFETY: proc_bsdinfo is plain data, for which all zeroes is valid.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = size_of::<libc::proc_bsdinfo>() as c_int;
    let into = std::ptr::from_mut(&mut info).cast::<c_void>();
    // SAFETY: `info` is `size` bytes long. The 1 includes those that have ended.
    if unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 1, into, size) } == size {
        let time = SystemTime::UNIX_EPOCH
            + Duration::from_secs(info.pbi_start_tvsec)
            + Duration::from_micros(info.pbi_start_tvusec);
        return Ok(Some(Started {
            time: Some(time),
            parent: info.pbi_ppid as libc::pid_t,
            has_ended: info.pbi_status == libc::SZOMB,
        }));
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ESRCH) => Ok(None),
        Some(libc::EPERM) => Ok(Some(Started {
            time: None,
            parent: 0,
            has_ended: false,
        })),
        _ => Err(err),
    }
}

/// The numbers of all processes at one moment: the kernel copies them under the lock that a
/// new process needs. Whatever lives then, or a parent of it, is in there.
fn all_processes() -> io::Result<Vec<libc::pid_t>> {
    let mut size = 4096;
    loop {
        let mut pids = vec![0; size];
        let bytes = (size * size_of::<libc::pid_t>()) as c_int;
        // SAFETY: the buffer is `bytes` long.
        let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        let count = usize::try_from(count).map_err(|_| io::Error::last_os_error())?;
        if count == 0 {
            return Err(io::Error::other("no processes are visible"));
        }
        // A full list can lack some.
        if count < size {
            pids.truncate(count);
            pids.retain(|pid| *pid > 0);
            return Ok(pids);
        }
        size *= 2;
    }
}

/// A process in a sandbox like that of a build, which shows that those can be found.
struct Control(Child);

impl Control {
    /// As jdix starts a builder, with only what the program needs.
    const PROFILE: &str = r#"(version 1)
(deny default)
(allow process-exec file-read* (literal "/bin/cat"))
(allow file-read* (literal "/") (literal "/usr/lib/dyld") (subpath "/System/Library/dyld")
  (subpath "/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld"))"#;

    fn start() -> io::Result<Self> {
        // It ends with its input, so also with mise.
        let child = Command::new("/usr/bin/sandbox-exec")
            .args(["-p", Self::PROFILE, "/bin/cat"])
            .env_clear()
            .stdin(Stdio::piped())
            // It may not even look at /dev/null.
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self(child))
    }

    fn pid(&self) -> libc::pid_t {
        self.0.id() as libc::pid_t
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Wait until no process of a build of this user is left, for at most `limit`. A build of
/// another mise counts too, as nothing tells them apart. The error says why that isn't known.
pub(super) fn confirm_none(limit: Duration) -> Result<()> {
    confirm_none_of(limit, |_| true)
}

/// As [confirm_none], but only for the processes that `counts` is true for.
fn confirm_none_of(limit: Duration, counts: impl Fn(libc::pid_t) -> bool) -> Result<()> {
    let deadline = Instant::now() + limit;
    let seatbelt = Seatbelt::find()
        .ok_or_else(|| err!("this macOS can't tell which processes are in a sandbox"))?;
    let control = Control::start()?;
    let mut others = None;
    let mut ended = BTreeSet::new();
    // The control is in its sandbox a moment after it started.
    while Instant::now() < deadline {
        if let Some(mut found) = seatbelt.builders(&mut ended)?
            && let Some(at) = found.iter().position(|pid| *pid == control.pid())
        {
            found.swap_remove(at);
            found.retain(|pid| counts(*pid));
            if found.is_empty() {
                return Ok(());
            }
            others = Some(found.len());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    ensure!(
        others.is_none(),
        "a process in the sandbox of a build is still running"
    );
    Err(err!("macOS doesn't show which processes are in a sandbox"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process that left its group and its parent, and closed everything it had.
    struct Detached(libc::pid_t);

    impl Detached {
        fn start() -> Result<Self> {
            // It says its number last, so it has done all that by then. It ends by itself if the
            // test is killed.
            const PERL: &str = "use POSIX; exit if fork; setsid(); exit if fork; \
                 POSIX::close($_) for 0, 2..20; syswrite(STDOUT, $$); POSIX::close(1); sleep 60";
            // Without the folders of [READABLE], as for a build.
            const PROFILE: &str = r#"(version 1)
(allow default)
(deny file-read-data (literal "/usr/share") (literal "/System/Library/Fonts"))"#;
            let output = Command::new("/usr/bin/sandbox-exec")
                .args(["-p", PROFILE, "/usr/bin/perl", "-e", PERL])
                .output()?;
            ensure!(output.status.success(), "{output:?}");
            Ok(Self(String::from_utf8(output.stdout)?.parse()?))
        }
    }

    impl Drop for Detached {
        fn drop(&mut self) {
            // SAFETY: it sleeps for a minute, so the number is still its own.
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }

    /// Only looks at the process that it started: other tests, and other jobs of the same user on
    /// a CI Mac, can have builds of their own.
    #[test]
    fn a_detached_process_of_a_build_is_found_until_it_ends() -> Result<()> {
        // For all of it, as nextest ends the test after 10 seconds without an error.
        let deadline = Instant::now() + Duration::from_secs(8);
        let left = || deadline.saturating_duration_since(Instant::now());
        let detached = Detached::start()?;
        let detached_pid = detached.0;
        let is_it = |pid| pid == detached_pid;
        let seatbelt = Seatbelt::find().ok_or_else(|| err!("no sandbox_check"))?;
        assert!(seatbelt.is_builder(detached_pid)?);
        // However busy the computer is, this is never `Ok`. It can take a few tries to see it.
        loop {
            let err = confirm_none_of(Duration::from_millis(100), is_it).unwrap_err();
            if err.to_string().contains("is still running") {
                break;
            }
            assert!(!left().is_zero(), "{err}");
        }
        drop(detached);
        confirm_none_of(left(), is_it)?;

        // One that ended, but that nobody asks for its result, is no reason to be unsure.
        let mut child = Command::new("/usr/bin/true").spawn()?;
        let pid = child.id() as libc::pid_t;
        while !started(pid)?.is_some_and(|process| process.has_ended) {
            std::thread::sleep(Duration::from_millis(5));
        }
        confirm_none_of(left(), is_it)?;
        child.wait()?;
        assert!(started(pid)?.is_none());
        assert!(started(1)?.is_some_and(|process| process.time.is_none()));
        assert!(all_processes()?.contains(&(std::process::id() as libc::pid_t)));
        Ok(())
    }
}
