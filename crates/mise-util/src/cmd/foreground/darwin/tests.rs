use super::*;
use crate::cmd::{CmdLineRunner, track_sigint};
use nix::sys::signal::{SIGTERM, kill, killpg};
use nix::unistd::{Pid, getpgrp};
use std::fs;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const CASE: &str = "__MISE_TEST_MAC_FOREGROUND";

fn helper(case: &str) -> io::Result<Command> {
    let name = concat!(module_path!(), "::foreground_interrupt");
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["--exact", name.split_once("::").unwrap().1, "--nocapture"])
        .env(CASE, case)
        .stdin(Stdio::piped());
    Ok(command)
}

#[test]
fn foreground_interrupt() -> jdx_err::Result<()> {
    if let Ok(case) = std::env::var(CASE) {
        if case == "app" {
            static HITS: AtomicUsize = AtomicUsize::new(0);
            // SAFETY: the handler only increments an atomic counter.
            unsafe {
                signal_hook::low_level::register(nix::libc::SIGINT, || {
                    HITS.fetch_add(1, Ordering::Relaxed);
                })?;
            }
            fs::write("ready", "")?;
            let start = Instant::now();
            while HITS.load(Ordering::Relaxed) == 0 && start.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(2));
            }
            std::thread::sleep(Duration::from_millis(100));
            fs::write("hits", HITS.load(Ordering::Relaxed).to_string())?;
            return Ok(());
        }
        return exercise(&case);
    }
    // Signal handlers and a private controlling PTY belong only to the
    // disposable helper, never the test runner's process group.
    for case in ["terminal", "parent", "group"] {
        let root = tempfile::tempdir()?;
        let mut child = helper(case)?.current_dir(root.path()).spawn()?;
        let limit = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.try_wait()? {
                assert!(status.success(), "{case}: {status}");
                assert_eq!(fs::read_to_string(root.path().join("hits"))?, "1", "{case}");
                break;
            }
            if Instant::now() >= limit {
                let _ = child.kill();
                let _ = child.wait();
                jdx_err::bail!("timeout in {case}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    Ok(())
}

fn exercise(case: &str) -> jdx_err::Result<()> {
    track_sigint();
    nix::unistd::setsid()?;
    let pty = nix::pty::openpty(None, None)?;
    // SAFETY: only a private PTY in our own session. TIOCSCTTY takes no pointer.
    assert_eq!(
        unsafe { nix::libc::ioctl(pty.slave.as_raw_fd(), nix::libc::TIOCSCTTY.into(), 0) },
        0
    );
    nix::unistd::dup2_stderr(&pty.slave)?;
    assert_eq!(nix::unistd::tcgetpgrp(io::stderr())?, Pid::this());
    assert_eq!(getpgrp(), Pid::this());
    // Closing the private master should not terminate the helper.
    signal_hook::flag::register(nix::libc::SIGHUP, Arc::new(AtomicBool::new(false)))?;
    drop(ForegroundWatch::arm());
    let watch = ForegroundWatch::arm();
    let mut child = helper("app")?.spawn()?;
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let start = Instant::now();
            while !std::path::Path::new("ready").exists() {
                assert!(start.elapsed() < Duration::from_secs(2));
                std::thread::sleep(Duration::from_millis(1));
            }
            match case {
                "parent" => kill(Pid::this(), SIGINT).unwrap(),
                "group" => killpg(getpgrp(), SIGINT).unwrap(),
                "terminal" => {
                    nix::unistd::write(&pty.master, &[3]).unwrap();
                }
                _ => unreachable!(),
            }
            while !crate::cancel::is_cancelled() {
                assert!(start.elapsed() < Duration::from_secs(3));
                std::thread::sleep(Duration::from_millis(1));
            }
            CmdLineRunner::kill_all(SIGINT);
            CmdLineRunner::kill_all(SIGTERM);
        });
        let (status, deadline) = watch.wait(&mut child, Duration::from_millis(500)).unwrap();
        assert!(deadline.is_some());
        println!("{case} app {status}");
        assert!(status.success());
    });
    assert_eq!(
        nix::sys::wait::waitpid(None, Some(nix::sys::wait::WaitPidFlag::WNOHANG)),
        Err(nix::errno::Errno::ECHILD)
    );
    Ok(())
}
