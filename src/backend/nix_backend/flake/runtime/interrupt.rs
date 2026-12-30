//! Ends the sandboxes of a build when a signal ends mise, and proves that nothing of them
//! is left. Only then may the marker of the build go, see [super::lease].
//!
//! The kernel ends all processes of a PID namespace with its first one, also those that
//! detached themselves, and that first process stays visible until they are gone. mise is a
//! child subreaper during a build. So what a dead parent leaves behind becomes a child of
//! mise, and the first process of a sandbox always is a descendant of mise. If the whole
//! process table has no living descendant of mise, no sandbox is left.
//!
//! A program that the user started in a sandbox is not killed: SIGTERM and SIGHUP are passed
//! on to it, and mise waits until it has ended.
//!
//! What is killed or gets a signal only has to be seen. The proof also needs a `/proc` that
//! shows every process, see [Processes::read_all].
//!
//! macOS has neither of the two. A process there can leave its process group and its
//! parent, and then nothing connects it with the build. So the marker stays there.
use jdx_err::{Result, ensure};
use mise_util::wind_down;
use nix::libc;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(50);
/// How long to look for the program in a `/proc` that can hide it.
const UNSEEN: Duration = Duration::from_secs(2);

static BUILDS: Mutex<Builds> = Mutex::new(Builds {
    count: 0,
    programs: 0,
    kill_programs: false,
    watched: false,
    subreaper: Subreaper::Off,
});
static CHANGED: Condvar = Condvar::new();

struct Builds {
    /// Of builds and programs.
    count: usize,
    programs: usize,
    /// Whether Ctrl-C ends a program with its sandbox.
    kill_programs: bool,
    watched: bool,
    subreaper: Subreaper,
}

#[derive(Clone, Copy, PartialEq)]
enum Subreaper {
    Off,
    /// For the builds only.
    Ours,
    /// Something else had made mise one.
    Kept,
}

fn builds() -> MutexGuard<'static, Builds> {
    BUILDS.lock().unwrap_or_else(|err| err.into_inner())
}

/// A build with sandboxes. Make it before the first one starts, and drop it after what the
/// build leaves behind is cleaned up: an interrupted mise waits for that.
#[must_use]
pub(in super::super) struct Build {
    program: bool,
    _guard: wind_down::Guard,
}

/// It is an error if mise already exits, as it no longer waits for a build then.
pub(in super::super) fn build() -> Result<Build> {
    start(wind_down::guard(), None)
}

/// As [build], for a program or shell of the user in a sandbox. Whether `kill` is set or
/// not, SIGTERM and SIGHUP go to the program, once for each sandbox. With `kill`, Ctrl-C
/// ends the sandbox. Without, the caller handles it.
pub(in super::super) fn program(kill: bool) -> Result<Build> {
    start(wind_down::program(), Some(kill))
}

fn start(guard: wind_down::Guard, program: Option<bool>) -> Result<Build> {
    // Not before there is a guard: from then on an exiting mise waits.
    ensure!(!wind_down::ending(), "mise was interrupted");
    let mut builds = builds();
    builds.count += 1;
    if let Some(kill) = program {
        builds.programs += 1;
        builds.kill_programs = kill;
    }
    if builds.count == 1 {
        builds.subreaper = match nix::sys::prctl::get_child_subreaper() {
            Ok(true) => Subreaper::Kept,
            Ok(false) if nix::sys::prctl::set_child_subreaper(true).is_ok() => Subreaper::Ours,
            _ => Subreaper::Off,
        };
    }
    if !builds.watched {
        // Without the thread a signal still ends mise, and the marker stays.
        builds.watched = std::thread::Builder::new().spawn(watch).is_ok();
    }
    Ok(Build {
        program: program.is_some(),
        _guard: guard,
    })
}

impl Drop for Build {
    fn drop(&mut self) {
        let mut builds = builds();
        builds.count -= 1;
        builds.programs -= usize::from(self.program);
        if builds.count == 0 {
            if builds.subreaper == Subreaper::Ours {
                let _ = nix::sys::prctl::set_child_subreaper(false);
            }
            builds.subreaper = Subreaper::Off;
            CHANGED.notify_all();
        }
    }
}

/// Runs while there is a build or program. Once a signal asks mise to stop, it ends every
/// sandbox of a build, also those that jdix still starts before it notices.
fn watch() {
    let mut asked = None;
    let mut told = BTreeSet::new();
    let mut reaper = Reaper::new();
    loop {
        let (mut builds, _) = CHANGED
            .wait_timeout_while(builds(), TICK, |builds| builds.count != 0)
            .unwrap_or_else(|err| err.into_inner());
        if builds.count == 0 {
            builds.watched = false;
            drop(builds);
            if let Ok(processes) = Processes::read() {
                processes.reap_sandboxes();
            }
            return;
        }
        let program = builds.programs == builds.count;
        let kill = builds.kill_programs;
        drop(builds);
        if !wind_down::requested() {
            asked = None;
            // A shell can be open for days, and little is left behind meanwhile.
            if !program {
                reaper.run();
            }
            continue;
        }
        if program {
            let asked = *asked.get_or_insert_with(Instant::now);
            let processes = Processes::read();
            // Ctrl-C can follow a signal that the program ignores.
            if mise_util::cancel::is_cancelled() {
                if kill && let Ok(processes) = processes {
                    processes.end_sandboxes();
                }
            } else if let Some(signal) = wind_down::termination_signal() {
                if let Ok(processes) = processes {
                    processes.tell_programs(signal, &mut told);
                }
                // mise would wait for a program that doesn't know of the signal. The marker stays.
                if told.is_empty() && asked.elapsed() > UNSEEN && Processes::read_all().is_err() {
                    wind_down::exit_if_terminated();
                }
            }
            continue;
        }
        let asked = *asked.get_or_insert_with(Instant::now);
        if let Ok(processes) = Processes::read() {
            processes.end_sandboxes();
        }
        // Normally `main` does this. Whatever keeps it from that must not keep mise alive.
        if asked.elapsed() > wind_down::LIMIT + Duration::from_secs(3) {
            wind_down::exit_if_terminated();
        }
    }
}

/// Wait until no process that mise started is left, nor any that those started. The error
/// says why that is not known.
pub(super) fn confirm_gone() -> io::Result<()> {
    if builds().subreaper == Subreaper::Off {
        return Err(io::Error::other("processes could have detached themselves"));
    }
    let deadline = Instant::now() + wind_down::LIMIT;
    // The first process of a sandbox is in every reading. A shell that starts one could
    // hide in a single reading, by handing over to a child with a lower number.
    let mut clean = 0;
    while clean < 2 {
        clean = if Processes::read_all()?.any_descendant() {
            0
        } else {
            clean + 1
        };
        if Instant::now() > deadline {
            return Err(io::Error::other("a process is still running"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

struct Process {
    name: String,
    state: char,
    parent: i32,
    session: i32,
    started: u64,
}

impl Process {
    fn read(pid: i32) -> io::Result<Self> {
        let stat = fs::read(format!("/proc/{pid}/stat"))?;
        Self::parse(&String::from_utf8_lossy(&stat))
            .ok_or_else(|| io::Error::other(format!("unexpected /proc/{pid}/stat")))
    }

    // The name can have spaces and parentheses.
    fn parse(stat: &str) -> Option<Self> {
        let (head, fields) = stat.rsplit_once(") ")?;
        let fields: Vec<_> = fields.split_ascii_whitespace().collect();
        Some(Self {
            name: head.split_once(" (")?.1.to_owned(),
            state: fields.first()?.chars().next()?,
            parent: fields.get(1)?.parse().ok()?,
            session: fields.get(3)?.parse().ok()?,
            started: fields.get(19)?.parse().ok()?,
        })
    }

    /// Whether it has ended and waits for its parent. A process whose first thread ended
    /// looks the same, but still has others.
    fn is_dead(&self, pid: i32) -> bool {
        matches!(self.state, 'Z' | 'X') && !has_threads(count_tasks(pid))
    }
}

fn count_tasks(pid: i32) -> io::Result<usize> {
    let tasks = fs::read_dir(format!("/proc/{pid}/task"))?;
    Ok(tasks.collect::<io::Result<Vec<_>>>()?.len())
}

/// Whether a process whose first thread ended has others. If that can't be told, it does.
fn has_threads(tasks: io::Result<usize>) -> bool {
    match tasks {
        Ok(tasks) => tasks > 1,
        Err(err) => !is_gone(&err),
    }
}

/// Whether reading a file of a process failed because there is no such process any more.
fn is_gone(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(libc::ESRCH)
}

/// The numbers of a process in the PID namespaces it is in, from that of `/proc` inwards.
fn numbers(pid: i32) -> Option<Vec<i32>> {
    let status = fs::read(format!("/proc/{pid}/status")).ok()?;
    let status = String::from_utf8_lossy(&status);
    let pids = status.lines().find_map(|l| l.strip_prefix("NSpid:"))?;
    pids.split_ascii_whitespace()
        .map(|n| n.parse().ok())
        .collect()
}

/// How many PID namespaces a process is in, counted from the one of `/proc`.
fn namespaces(pid: i32) -> Option<usize> {
    Some(numbers(pid)?.len())
}

/// The number of a process in its own PID namespace.
fn inner_pid(pid: i32) -> Option<i32> {
    numbers(pid)?.last().copied()
}

struct Processes {
    own: i32,
    all: BTreeMap<i32, Process>,
}

/// `None` if the process ended after the folder was read, or with `skip_unreadable` if it is
/// one of another user that `hidepid` protects.
fn shown(process: io::Result<Process>, skip_unreadable: bool) -> io::Result<Option<Process>> {
    match process {
        Err(err) if is_gone(&err) => Ok(None),
        Err(err) if skip_unreadable && err.kind() == io::ErrorKind::PermissionDenied => Ok(None),
        process => process.map(Some),
    }
}

impl Processes {
    /// Every process there is, or an error if `/proc` hides some.
    fn read_all() -> io::Result<Self> {
        if hides_processes(&fs::read_to_string("/proc/self/mountinfo")?) {
            return Err(io::Error::other("/proc does not show all processes"));
        }
        Self::table(false)
    }

    /// The processes that `/proc` shows and lets mise read.
    fn read() -> io::Result<Self> {
        Self::table(true)
    }

    fn table(skip_unreadable: bool) -> io::Result<Self> {
        let own = std::process::id() as i32;
        // Another /proc numbers processes differently.
        if fs::read_link("/proc/self")?.as_os_str() != own.to_string().as_str() {
            return Err(io::Error::other("/proc is that of another PID namespace"));
        }
        let mut all = BTreeMap::new();
        for entry in fs::read_dir("/proc")? {
            let name = entry?.file_name();
            let Some(pid) = name.to_str().and_then(|name| name.parse().ok()) else {
                continue;
            };
            if let Some(process) = shown(Process::read(pid), skip_unreadable)? {
                all.insert(pid, process);
            }
        }
        Ok(Self { own, all })
    }

    /// Whether `pid` descends from mise. `None` if a parent has ended since it was read,
    /// so that the process has another one by now.
    fn descends(&self, pid: i32) -> Option<bool> {
        let mut pid = pid;
        // Numbers can be reused while the table is read, so there could be a circle.
        for _ in 0..=self.all.len() {
            let parent = self.all.get(&pid)?.parent;
            if parent == self.own {
                return Some(true);
            }
            if parent == 0 {
                return Some(false);
            }
            pid = parent;
        }
        None
    }

    /// Whether a descendant of mise lives, or could.
    fn any_descendant(&self) -> bool {
        self.all
            .iter()
            .any(|(pid, process)| self.descends(*pid) != Some(false) && !process.is_dead(*pid))
    }

    /// The first process of a sandbox can end after Bubblewrap's outer one, and then
    /// becomes a child of mise that nothing else reaps. What mise starts itself, and may
    /// still wait for, is in the PID namespace of mise.
    fn reap_sandboxes(&self) {
        let Some(outside) = namespaces(self.own) else {
            return;
        };
        for (pid, process) in &self.all {
            if process.parent == self.own
                && process.is_dead(*pid)
                && namespaces(*pid).is_some_and(|inside| inside > outside)
            {
                reap(*pid);
            }
        }
    }

    /// The first process of each sandbox that Bubblewrap made for this mise.
    fn sandboxes(&self) -> Vec<(i32, &Process)> {
        let Some(outside) = namespaces(self.own) else {
            return Vec::new();
        };
        let sandboxes = self.all.iter().filter(|(pid, process)| {
            process.name == "bwrap"
                && self.descends(**pid) == Some(true)
                && !process.is_dead(**pid)
                && namespaces(**pid) == Some(outside + 1)
                && namespaces(process.parent) == Some(outside)
        });
        sandboxes.map(|(pid, process)| (*pid, process)).collect()
    }

    /// Kill the first process of each sandbox. Bubblewrap's outer process then ends with a
    /// failure, as if the builder had failed.
    fn end_sandboxes(&self) {
        for (pid, process) in self.sandboxes() {
            let _ = send(pid, process, libc::SIGKILL);
        }
    }

    /// Send `signal` to the program of each sandbox, which is the second process in it,
    /// unless it is in `told`. Like a signal that somebody sends to one process, this
    /// doesn't reach what the program started.
    fn tell_programs(&self, signal: i32, told: &mut BTreeSet<(i32, u64)>) {
        for (sandbox, _) in self.sandboxes() {
            for (pid, process) in &self.all {
                if process.parent == sandbox
                    && inner_pid(*pid) == Some(2)
                    && !told.contains(&(*pid, process.started))
                    && send(*pid, process, signal).is_ok()
                {
                    told.insert((*pid, process.started));
                }
            }
        }
    }
}

/// Whether a line of `mountinfo` says that `/proc` leaves out processes of others, or of
/// this user in another user namespace.
fn hides_processes(mountinfo: &str) -> bool {
    mountinfo
        .lines()
        .filter(|line| line.split(' ').nth(4) == Some("/proc"))
        .any(|line| line.contains("hidepid=") && !line.contains("hidepid=off"))
}

/// Signal exactly the process that was read, not one that got its number since.
fn send(pid: i32, expected: &Process, signal: i32) -> io::Result<()> {
    // SAFETY: a new descriptor that nothing else owns.
    let process = unsafe {
        let fd = libc::syscall(libc::SYS_pidfd_open, pid, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        OwnedFd::from_raw_fd(fd as i32)
    };
    if Process::read(pid)?.started != expected.started {
        return Ok(());
    }
    // SAFETY: the descriptor is open, and a null siginfo is allowed.
    let sent = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            process.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Never waits for a living process.
fn reap(pid: i32) {
    // SAFETY: no status pointer.
    unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
}

/// Reap what a sandbox leaves behind, so that a long build doesn't fill the process table.
struct Reaper {
    last: Instant,
    shells: Vec<(i32, u64, Instant)>,
}

impl Reaper {
    fn new() -> Self {
        Self {
            last: Instant::now(),
            shells: Vec::new(),
        }
    }

    /// Reads the process table at most once a second.
    fn run(&mut self) {
        if self.last.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.last = Instant::now();
        if let Ok(processes) = Processes::read() {
            processes.reap_sandboxes();
            self.reap_shells(&processes);
        }
    }

    /// jdix starts a small shell beside each sandbox, in a session of its own. It outlives
    /// its parent for a moment, so it becomes a child of mise, and nothing else would reap
    /// it. Commands that mise runs itself are reaped by who started them, long before this
    /// does it.
    fn reap_shells(&mut self, processes: &Processes) {
        const AFTER: Duration = Duration::from_secs(5);
        let dead = processes.all.iter().filter(|(pid, process)| {
            process.parent == processes.own
                && process.session == **pid
                && matches!(process.name.as_str(), "sh" | "bash" | "dash" | "busybox")
                && process.is_dead(**pid)
        });
        let mut shells = Vec::new();
        for (pid, process) in dead {
            let known = self
                .shells
                .iter()
                .find(|(known, started, _)| (known, started) == (pid, &process.started));
            let since = known.map_or_else(Instant::now, |(_, _, since)| *since);
            if since.elapsed() >= AFTER {
                reap(*pid);
            } else {
                shells.push((*pid, process.started, since));
            }
        }
        self.shells = shells;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_process_with_a_strange_name() {
        let stat = "42 (a) b (c) Z 7 42 43 0 -1 4 1 2 3 4 5 6 7 8 20 0 1 0 987 0 0";
        let process = Process::parse(stat).unwrap();
        assert_eq!(process.name, "a) b (c");
        assert_eq!((process.state, process.parent), ('Z', 7));
        assert_eq!((process.session, process.started), (43, 987));
        assert!(Process::parse("42 (short) R 1").is_none());
    }

    #[test]
    fn notices_a_proc_that_hides_processes() {
        let line =
            |options| format!("24 30 0:22 / /proc rw,nosuid shared:5 - proc proc {options}\n");
        assert!(!hides_processes(&line("rw")));
        assert!(!hides_processes(&line("rw,hidepid=off")));
        assert!(hides_processes(&line("rw,hidepid=invisible")));
        assert!(hides_processes(&line("rw,gid=5,hidepid=2")));
        let other = "25 30 0:23 / /mnt/proc rw - proc proc rw,hidepid=2\n";
        assert!(!hides_processes(&(line("rw") + other)));
    }

    fn process(parent: i32) -> Process {
        Process {
            name: "sh".into(),
            state: 'S',
            parent,
            session: 1,
            started: 1,
        }
    }

    #[test]
    fn a_process_without_a_known_parent_is_not_known_to_be_a_stranger() {
        let own = i32::MAX - 1;
        let table = |all| Processes { own, all };
        let strangers = || BTreeMap::from([(1, process(0)), (2, process(1)), (own, process(1))]);
        assert!(!table(strangers()).any_descendant());
        for parent in [own, i32::MAX] {
            let mut all = strangers();
            all.insert(i32::MAX - 2, process(parent));
            assert!(table(all).any_descendant());
        }
    }

    #[test]
    fn only_a_signal_does_without_an_unreadable_process() {
        let error = |code| Err(io::Error::from_raw_os_error(code));
        for code in [libc::EPERM, libc::EACCES] {
            assert!(shown(error(code), true).unwrap().is_none());
            assert!(shown(error(code), false).is_err());
        }
        for skip in [true, false] {
            assert!(shown(error(libc::ESRCH), skip).unwrap().is_none());
            assert!(shown(error(libc::EMFILE), skip).is_err());
            assert!(shown(Ok(process(1)), skip).unwrap().is_some());
        }
    }

    #[test]
    fn only_a_missing_process_has_no_threads() {
        assert!(!has_threads(Ok(1)) && has_threads(Ok(2)));
        let error = |code| Err(io::Error::from_raw_os_error(code));
        assert!(!has_threads(error(libc::ENOENT)));
        assert!(has_threads(error(libc::EMFILE)));
        assert!(has_threads(error(libc::EACCES)));
    }

    // In a process of its own, as it looks at all children.
    #[test]
    fn a_detached_grandchild_counts_until_it_ends() {
        const TASK: &str = "MISE_TEST_DETACHED_GRANDCHILD";
        if std::env::var_os(TASK).is_none() {
            let name = "a_detached_grandchild_counts_until_it_ends";
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([name, "--test-threads=1"])
                .env(TASK, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        }
        // Before a build, nothing would show that it detached itself.
        assert!(confirm_gone().is_err());
        let build = build().unwrap();
        confirm_gone().unwrap();
        let script = "setsid sh -c 'trap \"\" TERM INT HUP; echo $$; exec sleep 0.2' &";
        let output = std::process::Command::new("sh")
            .args(["-c", script])
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(output.success());
        assert!(Processes::read().unwrap().any_descendant());
        let started = Instant::now();
        confirm_gone().unwrap();
        assert!(started.elapsed() > Duration::from_millis(100));
        drop(build);
        assert!(!nix::sys::prctl::get_child_subreaper().unwrap());
    }
}
