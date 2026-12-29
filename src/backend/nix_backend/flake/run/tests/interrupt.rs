#[cfg(target_os = "linux")]
mod adopted;

use super::*;
use crate::cmd::{CmdLineRunner, track_sigint};
use nix::sys::signal::{SIGINT, kill};
use nix::unistd::{Pid, getpgid, getpgrp, getsid};
use std::process::Stdio;
use std::thread;
use std::time::Instant;

const MODE: &str = "__MISE_TEST_FLAKE_INTERRUPT";
/// The interrupt grace of the `grace` helper, see `orphan_grace`.
const ORPHAN_GRACE: Duration = Duration::from_secs(5);

// Exercise the full launch and marker cleanup on both Unix backends.
#[test]
fn cancelled_child_never_executes() -> Result<()> {
    use std::os::unix::process::CommandExt;

    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let cache = runtime::Runtime::open(root, "test")?;
    let mut dir = Prefix::new(root, &cache.lease)?;
    let mut command = workers::command("/bin/sh");
    command.current_dir(root).args(["-c", ": > started"]);
    // SAFETY: simulate the cancellation bit inherited at fork with an
    // atomic store in the child only, before the launch guard runs.
    unsafe {
        command.pre_exec(|| {
            mise_util::cancel::note_signal();
            Ok(())
        });
    }
    let guard = roots::NixRoot::test_guard(root, root)?;
    let err = run_foreground(command, &mut dir, &guard).unwrap_err();
    assert_eq!(
        err.downcast_ref::<io::Error>().unwrap().raw_os_error(),
        Some(nix::libc::ECANCELED)
    );
    assert!(!root.join("started").exists());
    assert!(!dir.retained);
    drop(dir);
    drop(cache);
    assert_eq!(fs::read_dir(root.join("runtime/store"))?.count(), 0);
    Ok(())
}

// Install real signal handlers only in a disposable test process. Hold its
// stdin open so even a broken waiter cannot leave the test app behind on EOF.
#[test]
fn parent_only_interrupt() -> Result<()> {
    if let Some(marker) = std::env::var_os(MODE) {
        let marker = Path::new(&marker);
        let mode = marker.file_name().unwrap().to_str().unwrap();
        if matches!(mode, "terminal" | "redirected" | "grace" | "pre-fork") {
            terminal_interrupt(marker.parent().unwrap(), mode)?;
            fs::write(marker, "130")?;
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        if matches!(mode, "adopted" | "after-exit") {
            adopted::exercise(marker.parent().unwrap(), mode)?;
            fs::write(marker, "130")?;
            return Ok(());
        }
        let code = exercise(mode)?;
        fs::write(marker, code.to_string())?;
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    interrupt_cases(&["late", "worker", "terminal", "redirected", "pre-fork"])?;
    #[cfg(target_os = "macos")]
    interrupt_cases(&["terminal"])?;
    interrupt_cases(&[
        "grace", "early", "cleanup", "missed", "stuck", "wrapper", "delayed",
    ])
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_parent_only_interrupt() -> Result<()> {
    if let Err(err) = jdix_nix_build::check_sandbox() {
        eprintln!("skipping sandbox interrupts because Bubblewrap is unavailable: {err}");
        return Ok(());
    }
    interrupt_cases(&[
        "sandbox-early",
        "sandbox-cleanup",
        "sandbox-wrapper",
        "sandbox-missed",
        "sandbox-stuck",
    ])
}

fn interrupt_cases(modes: &[&str]) -> Result<()> {
    let name = concat!(module_path!(), "::parent_only_interrupt");
    let (_, name) = name.split_once("::").unwrap();
    for &mode in modes {
        let tmp = tempfile::tempdir()?;
        let marker = tmp.path().join(mode);
        // The app may still need its controlling terminal with piped stdin.
        let terminal = nix::pty::openpty(None, None)?;
        #[cfg(target_os = "macos")]
        nix::fcntl::fcntl(
            &terminal.master,
            nix::fcntl::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK),
        )?;
        let mut helper = Command::new(std::env::current_exe()?)
            .args(["--exact", name, "--nocapture"])
            .env_remove("MISE_TASK_PGID_MANAGED")
            .env(MODE, &marker)
            .stdin(Stdio::piped())
            .stdout(Stdio::from(terminal.slave))
            .spawn()?;
        #[cfg(target_os = "linux")]
        if mode == "cleanup" {
            nix::unistd::write(&terminal.master, b"answer\n")?;
        }
        let mut limit = Duration::from_secs(8);
        if mode == "grace" {
            // It may wait out its longer grace on top of starting up.
            limit += ORPHAN_GRACE;
        }
        let deadline = Instant::now() + limit;
        let mut sent = false;
        loop {
            if matches!(mode, "terminal" | "redirected" | "grace" | "pre-fork")
                && !sent
                && tmp.path().join("send").exists()
            {
                nix::unistd::write(&terminal.master, &[3])?;
                sent = true;
            }
            // Darwin waits for pending terminal output at session exit.
            #[cfg(target_os = "macos")]
            let _ = nix::unistd::read(&terminal.master, &mut [0; 4096]);
            if let Some(status) = helper.try_wait()? {
                assert!(status.success(), "{mode}: {status}");
                let expected = if matches!(mode, "late" | "delayed") {
                    "0"
                } else {
                    "130"
                };
                assert_eq!(fs::read_to_string(&marker)?, expected, "{mode}");
                break;
            }
            if Instant::now() >= deadline {
                drop(terminal.master);
                let _ = helper.kill();
                let _ = helper.wait();
                jdx_err::bail!("{mode}: app did not stop");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
    Ok(())
}

// The intermediate shell exits before Ctrl-C. Keep the orphan's prefix
// alive through its 300 ms of cleanup.
fn orphan_grace(root: &Path) -> Result<()> {
    // Those 300 ms outlast the normal 100 ms wait. The interrupt grace must
    // also cover starting `sleep` and exiting, which a loaded runner can
    // delay past the production 500 ms. mise then rightly keeps the prefix.
    TEST_INTERRUPT_GRACE.set(ORPHAN_GRACE).unwrap();
    let cache = runtime::Runtime::open(root, "test")?;
    let mut dir = Prefix::new(root, &cache.lease)?;
    let path = dir.path.clone();
    let (wait, release) = io::pipe()?;
    let mut command = workers::command("/bin/sh");
    command
        .current_dir(root)
        .stdout(wait)
        .stderr(release)
        .args([
            "-c",
            r#"
        trap 'echo go >&2; exit 130' INT
        ( (trap '' INT; read -r line <&1 && /bin/sleep 0.3 && : > cleaned) 2>/dev/null & )
        : > send
        read -r line
        exit 91
        "#,
        ]);
    let result = run_app(command, &mut dir);
    assert_eq!(
        crate::exit::requested_exit_code(&result.unwrap_err()),
        Some(130)
    );
    drop(dir);
    assert!(root.join("cleaned").exists());
    assert!(!path.exists());
    assert_eq!(fs::read_dir(root.join("runtime/store"))?.count(), 0);
    Ok(())
}

#[cfg(target_os = "macos")]
fn terminal_interrupt(root: &Path, mode: &str) -> Result<()> {
    use std::os::fd::AsRawFd;

    track_sigint();
    nix::unistd::setsid()?;
    // SAFETY: only the disposable helper's private PTY. TIOCSCTTY takes no pointer.
    assert_eq!(
        unsafe { nix::libc::ioctl(io::stdout().as_raw_fd(), nix::libc::TIOCSCTTY.into(), 0) },
        0
    );
    assert_eq!(nix::unistd::tcgetpgrp(io::stdout())?, getpgrp());
    if mode == "grace" {
        return orphan_grace(root);
    }
    worker::check_live_worker(root, true)
}

// Deliver a real terminal interrupt with all standard streams redirected.
// Delay registration until the leader has exited and its worker is orphaned.
#[cfg(target_os = "linux")]
fn terminal_interrupt(root: &Path, mode: &str) -> Result<()> {
    use nix::unistd::dup2_stdout;
    track_sigint();
    nix::unistd::setsid()?;
    let _tty = fs::File::open(nix::unistd::ttyname(io::stdout())?)?;
    assert_eq!(nix::unistd::tcgetpgrp(io::stdout())?, getpgrp());
    if mode == "grace" {
        return orphan_grace(root);
    }
    dup2_stdout(fs::File::options().write(true).open("/dev/null")?)?;
    let mut command = workers::command("/bin/sh");
    guard_foreground_exec(&mut command);
    if mode == "pre-fork" {
        // Force a terminal Ctrl-C after the parent's last check but before
        // the child exists. It cannot have received the group signal.
        command.current_dir(root).args(["-c", ": > started"]);
        assert!(!mise_util::cancel::is_cancelled());
        fs::write(root.join("send"), "")?;
        let start = Instant::now();
        while !mise_util::cancel::is_cancelled() {
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(1));
        }
        let err = command.status().unwrap_err();
        assert_eq!(err.raw_os_error(), Some(nix::libc::ECANCELED));
        assert!(!root.join("started").exists());
        return Ok(());
    }
    command.current_dir(root).args([
        "-c",
        r#"
        if [ "$1" = redirected ]; then
            trap 'echo signal >> hits; : > delivered' INT
            : > send
            while [ ! -e delivered ]; do read -r line; done
            read -r line
            exit 0
        fi
        trap 'exit 130' INT
        /bin/sh -c 'trap "" INT; echo $$ > worker; : > send; exec /bin/sleep 6' &
        read -r line
        "#,
        "sh",
        mode,
    ]);
    let workers = workers::Workers::track(&mut command)?;
    let mut child = command.spawn()?;
    drop(command);
    let start = Instant::now();
    while !mise_util::cancel::is_cancelled()
        || if mode == "redirected" {
            !root.join("delivered").exists()
        } else {
            !workers.ready()?
        }
    {
        assert!(start.elapsed() < Duration::from_secs(3));
        thread::sleep(Duration::from_millis(1));
    }
    CmdLineRunner::kill_all(SIGINT);
    let (_, deadline) = workers.wait(&mut child)?;
    workers.finish(deadline)?;
    child.wait()?;
    if mode == "redirected" {
        assert_eq!(fs::read_to_string(root.join("hits"))?, "signal\n");
        return Ok(());
    }
    let worker: u32 = fs::read_to_string(root.join("worker"))?.trim().parse()?;
    if let Ok(stat) = fs::read_to_string(format!("/proc/{worker}/stat")) {
        assert!(stat.contains(") Z "), "{stat}");
    }
    Ok(())
}

fn exercise(mode: &str) -> Result<i32> {
    track_sigint();
    let sandboxed = mode.starts_with("sandbox-");
    let mode = mode.strip_prefix("sandbox-").unwrap_or(mode);
    // Only the monitor PID is host-visible for a sandboxed app.
    let pid_file = if sandboxed { "monitor" } else { "pid" };
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let cache = runtime::Runtime::open(root, "test")?;
    let mut dir = Prefix::new(root, &cache.lease)?;
    let path = dir.path.clone();
    drop(cache);
    let mut command = if sandboxed || matches!(mode, "late" | "delayed") {
        Command::new("/bin/sh")
    } else {
        workers::command("/bin/sh")
    };
    // Only this helper owns the private terminal. On Linux, a session
    // leader acquires a controlling terminal by reopening the slave.
    #[cfg(target_os = "linux")]
    if matches!(mode, "cleanup" | "late") && !sandboxed {
        nix::unistd::setsid()?;
        let _tty = fs::File::open(nix::unistd::ttyname(io::stdout())?)?;
        assert_eq!(nix::unistd::tcgetpgrp(io::stdout())?, getpgrp());
    }
    command.current_dir(root).args([
        "-c",
        r#"
        [ ! -t 0 ] && [ -t 1 ] || exit 88
        if [ "$2" = prompt ]; then
            read -r reply </dev/tty && [ "$reply" = answer ] || exit 89
        fi
        trap 'exit 99' TERM
        trap '/bin/sleep "$3" && echo done > cleaned; exit 0' INT
        if [ "$1" = stuck ]; then trap '' TERM INT; fi
        echo "$$" > pid
        if [ "$1" = worker ]; then
            # The app handles INT and exits, leaving an interrupt-ignoring worker.
            /bin/sh -c 'trap "" INT; echo $$ > worker; : > ready; exec /bin/sleep 6' &
        elif [ "$1" = wrapper ]; then
            # Wait synchronously for a real external child. A PID-only
            # interrupt leaves this command blocked until escalation.
            /bin/sh -c '
                trap "echo done > child-cleaned; exit 0" INT
                : > ready
                read -r line
            '
        else
            : > ready
        fi
        read -r line
    "#,
        "sh",
        mode,
        if cfg!(target_os = "linux") && mode == "cleanup" && !sandboxed {
            "prompt"
        } else {
            ""
        },
        // Cleanup takes longer than the time left in the grace period after
        // a late delivery, so only the cleanup window lets it finish.
        if mode == "delayed" { "0.5" } else { "0.1" },
    ]);
    if mode == "early" {
        interrupt_parent();
    }
    if matches!(mode, "late" | "delayed") {
        // Race a real, already running child with the sweep before registration.
        let mut child = command.spawn()?;
        let start = Instant::now();
        while !root.join("ready").exists() {
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(1));
        }
        interrupt_parent();
        CmdLineRunner::kill_all(SIGINT);
        let status = if mode == "late" {
            RunningPidGuard::wait_foreground(&mut child, Duration::from_millis(500))?.0
        } else {
            // Deliver at most 60 ms before the grace period ends. A cleanup
            // window much longer than the trap's work keeps a loaded runner
            // from failing the test, which still fails without the window.
            let start = Instant::now();
            let windows = (Duration::from_millis(500), Duration::from_secs(5));
            RunningPidGuard::wait_supervised(&mut child, windows, |pid| {
                start.elapsed() >= Duration::from_millis(440)
                    && kill(Pid::from_raw(pid as i32), SIGINT).is_ok()
            })?
        };
        assert!(root.join("cleaned").exists());
        return Ok(status.code().unwrap());
    }
    let result = thread::scope(|scope| {
        if mode != "early" {
            scope.spawn(|| {
                let start = Instant::now();
                while !root.join("ready").exists() || !root.join(pid_file).exists() {
                    assert!(start.elapsed() < Duration::from_secs(3));
                    thread::sleep(Duration::from_millis(1));
                }
                let pid = Pid::from_raw(
                    fs::read_to_string(root.join(pid_file))
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap(),
                );
                let group = getpgid(Some(pid)).unwrap();
                let session = getsid(Some(pid)).unwrap();
                interrupt_parent();
                // The two dispatches made by exit_signal and main on Ctrl-C.
                // A child registered between the two misses the first pass.
                if mode != "missed" {
                    CmdLineRunner::kill_all(SIGINT);
                }
                crate::exit::kill_all();
                assert_eq!(group, if sandboxed { pid } else { getpgrp() });
                assert_eq!(session, getsid(None).unwrap());
            });
        }
        #[cfg(target_os = "linux")]
        if sandboxed {
            return sandbox::run(&dir.lease, || launch_sandbox(root, command));
        }
        run_app(command, &mut dir).wrap_err("running verified flake app")
    });
    drop(dir);
    let code = crate::exit::requested_exit_code(&result.unwrap_err()).unwrap();
    assert!(!path.exists());
    assert_eq!(fs::read_dir(root.join("runtime/store"))?.count(), 0);
    if mode == "early" {
        assert!(!root.join(pid_file).exists());
    } else {
        let pid = Pid::from_raw(fs::read_to_string(root.join(pid_file))?.trim().parse()?);
        assert_eq!(kill(pid, None), Err(nix::errno::Errno::ESRCH));
        #[cfg(target_os = "linux")]
        if mode == "worker" {
            let worker: u32 = fs::read_to_string(root.join("worker"))?.trim().parse()?;
            // An orphan can still be waiting for init to reap it.
            if let Ok(stat) = fs::read_to_string(format!("/proc/{worker}/stat")) {
                assert!(stat.contains(") Z "), "{stat}");
            }
        }
        if mode == "wrapper" {
            assert!(root.join("child-cleaned").exists());
        }
        if mode != "stuck" {
            assert!(root.join("cleaned").exists());
        }
    }
    Ok(code)
}

fn interrupt_parent() {
    kill(Pid::this(), SIGINT).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !mise_util::cancel::is_cancelled() {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
}

// Exercise real Bubblewrap signal routing with a disposable writable
// marker directory. The production cached program only mounts its store.
#[cfg(target_os = "linux")]
fn launch_sandbox(root: &Path, command: Command) -> Result<std::process::Child> {
    use std::os::unix::process::CommandExt;

    let child = Command::new("/usr/bin/bwrap")
        .env_clear()
        .process_group(0)
        .args([
            "--die-with-parent",
            "--new-session",
            "--unshare-all",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
        ])
        .args([
            "--ro-bind",
            "/bin/sh",
            "/bin/sh",
            "--ro-bind",
            "/bin/sleep",
            "/bin/sleep",
        ])
        .args([
            "--ro-bind-try",
            "/lib",
            "/lib",
            "--ro-bind-try",
            "/lib64",
            "/lib64",
        ])
        .arg("--bind")
        .arg(root)
        .args(["/work", "--chdir", "/work", "--"])
        .arg(command.get_program())
        .args(command.get_args())
        .spawn()?;
    let pending = root.join("monitor.tmp");
    fs::write(&pending, child.id().to_string())?;
    fs::rename(pending, root.join("monitor"))?;
    Ok(child)
}
