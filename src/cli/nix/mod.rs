mod build;
mod dev;
mod eval;
mod lock;
mod run;
mod store;
mod update;
#[cfg(nix_store)]
mod witness;

use jdx_err::Result;
#[cfg(nix_store)]
pub(crate) use witness::run_if_witness;

/// [experimental] Develop, build, run, lock and inspect local flakes, and manage mise's Nix store
///
/// Named like jdix's commands, without installing Nix. So far mise has dev,
/// build, run, eval, lock, update and store; build selects an output with --output NAME,
/// not jdix's ref^out syntax. To use a flake's development shell in mise's
/// own commands, pass --flake to mise exec, mise run or mise env.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(crate) struct Nix {
    #[usage(subcommand)]
    command: Command,
}

#[derive(Debug, usage_rs::Subcommands)]
enum Command {
    Build(build::Build),
    #[usage(visible_alias = "develop")]
    Dev(dev::Dev),
    Eval(eval::Eval),
    Lock(lock::Lock),
    Run(run::Run),
    Store(store::Store),
    Update(update::Update),
}

impl Nix {
    pub(crate) async fn run(self) -> Result<()> {
        match self.command {
            Command::Build(args) => args.run().await,
            Command::Dev(args) => args.run().await,
            Command::Eval(args) => args.run().await,
            Command::Lock(args) => args.run().await,
            Command::Run(args) => args.run().await,
            Command::Store(cmd) => cmd.run(),
            Command::Update(args) => args.run().await,
        }
    }

    /// `mise nix store gc --dry-run`, also spelled with the root -n.
    pub(crate) fn is_dry_run(&self) -> bool {
        matches!(&self.command, Command::Store(store) if store.is_dry_run())
    }

    pub(crate) fn inherit_dry_run(&mut self, dry_run: bool) {
        match &mut self.command {
            Command::Store(store) => store.inherit_dry_run(dry_run),
            Command::Build(build) => build.inherit_dry_run(dry_run),
            Command::Lock(lock) => lock.inherit_dry_run(dry_run),
            Command::Update(update) => update.inherit_dry_run(dry_run),
            _ => {}
        }
    }

    /// `mise nix lock --check` writes nothing, so nothing is pruned before it.
    pub(crate) fn is_lock_check(&self) -> bool {
        matches!(&self.command, Command::Lock(lock) if lock.is_check())
    }

    /// Store cleanup runs alone, without mise's other automatic pruning.
    pub(crate) fn is_store_gc(&self) -> bool {
        matches!(&self.command, Command::Store(store) if store.is_gc())
    }
}

/// What to use instead, for a command that starts a shell in the Nix guides.
pub(crate) fn usage_hint(
    argv: &[&std::ffi::OsStr],
    err: &usage_rs::Error<'_, '_>,
) -> Option<&'static str> {
    // The commands that the parser enters. A word can also be the value of a flag, or a tool.
    let mut parser = usage_rs::Parser::new(crate::cli::Cli::command(), argv);
    let mut commands = vec![];
    while let Some(Ok(event)) = parser.next_event() {
        if let usage_rs::Event::Command(command) = event {
            commands.push(command.name);
        }
    }
    match err {
        usage_rs::Error::MissingRequired { .. } if commands == ["nix", "dev"] => Some(
            "To run one command in the development shell: mise nix develop -- COMMAND\n\
             To open a shell with it: mise exec --flake -- bash",
        ),
        usage_rs::Error::UnexpectedArg { token: b"shell" } if commands == ["nix"] => {
            Some("To run a tool from nixpkgs: mise exec nix:TOOL -- COMMAND")
        }
        _ => None,
    }
}

#[derive(Debug, usage_rs::Args)]
struct Source {
    /// Local directory with an optional #name (defaults to the nearest flake)
    #[usage(value_name = "FLAKE")]
    reference: Option<String>,

    /// Has no effect. mise always evaluates a trusted flake with the limits
    /// that this option used to set.
    #[usage(long, hide = true)]
    large_eval: bool,

    /// On Linux, approve one generated input during evaluation. Review the
    /// generator first. On a cache miss, mise can fetch a pinned source or
    /// run a builder in Bubblewrap. Repeat each /nix/store/...drv^output
    /// approval for offline reuse. Trusted flakes on Linux and macOS can
    /// download supported hash-pinned single files and reuse them offline
    /// without this flag. Unlike direct pinned sources, these derivation
    /// outputs require local builds even when cached. Both --no-build and
    /// nix.local_builds = false block them.
    #[usage(long, value_name = "DRV^OUTPUT")]
    build_import: Vec<String>,
}

#[cfg(nix_store)]
impl Source {
    /// A generated input is built locally on a cache miss, so it follows the
    /// same policy as every other local build.
    fn request(self, no_build: bool) -> Result<crate::backend::nix_flake::Request> {
        use crate::config::Settings;
        jdx_err::ensure!(
            self.build_import.is_empty() || !no_build && Settings::get().nix.local_builds,
            "--build-import can build its generator locally, which --no-build and nix.local_builds = false disallow"
        );
        if self.large_eval {
            debug!("--large-eval has no effect any more");
        }
        Ok(crate::backend::nix_flake::Request {
            reference: self.reference.unwrap_or_default(),
            build_import: self.build_import,
            local_builds: crate::backend::nix_flake::local_builds_enabled(no_build),
            prompt_trust: false,
        })
    }
}

/// Start `command` and wait for it, as a command run in a flake shell's
/// environment: mise stays alive to keep the shell's inputs. The command runs
/// in its own process group, as a job of its own would. When mise's group
/// has the terminal on stdin, the command's group gets it, so the terminal's
/// signals (interrupt, quit, suspend, resize) reach the command alone, and a
/// stopped command stops mise, whose shell then sees its job stop and can
/// continue it, in the foreground or not. A command a script starts in the
/// background reads /dev/null, so it never takes the script's terminal.
/// Without that terminal the command stays in mise's group, so that a kill or
/// stop of the group, which mise cannot pass on, still includes it, and it
/// can open the terminal itself.
/// A signal sent to mise or to mise's group, as a service manager or a
/// script sends it, reaches the command once, since the command would have
/// had that PID and group had mise replaced itself: mise passes on what the
/// command did not get itself (see [witness]). The command is not reaped until
/// forwarding has stopped, so its PID cannot be reused by then. The outer
/// error is mise's own; the inner one is the command's failure to start.
#[cfg(nix_store)]
pub(super) fn supervise(
    command: &mut std::process::Command,
) -> Result<std::io::Result<std::process::ExitStatus>> {
    use nix::sys::signal::{SigSet, SigmaskHow, Signal, pthread_sigmask};
    crate::ui::ctrlc::exit_on_ctrl_c(false);
    // Taking the terminal back from the command's group, once mise's own is
    // in the background, must not stop mise.
    let mut ttou = SigSet::empty();
    ttou.add(Signal::SIGTTOU);
    let mut mask = SigSet::empty();
    pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&ttou), Some(&mut mask))?;
    let result = supervise_with_ttou_blocked(command, mask);
    pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&mask), None)?;
    result
}

/// The signals mise passes on to the command.
#[cfg(nix_store)]
const FORWARDED: [nix::libc::c_int; 8] = {
    use signal_hook::consts::*;
    [
        SIGTERM, SIGHUP, SIGINT, SIGQUIT, SIGTSTP, SIGUSR1, SIGUSR2, SIGCONT,
    ]
};

#[cfg(nix_store)]
fn supervise_with_ttou_blocked(
    command: &mut std::process::Command,
    original_mask: nix::sys::signal::SigSet,
) -> Result<std::io::Result<std::process::ExitStatus>> {
    use nix::sys::signal::{SigSet, SigmaskHow, Signal, pthread_sigmask};
    use signal_hook::consts::SIGCONT;
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
    use std::os::unix::process::CommandExt;
    let terminal = Terminal::open();
    // Registered before the command starts, so a signal in between is
    // queued for it rather than ending mise.
    let mut signals = signal_hook::iterator::SignalsInfo::<
        signal_hook::iterator::exfiltrator::WithRawSiginfo,
    >::new(FORWARDED)?;
    let handle = signals.handle();
    let foreground_fd = terminal
        .as_ref()
        .filter(|tty| tty.is_foreground())
        .map(|tty| tty.fd.as_raw_fd());
    let foreground = foreground_fd.is_some();
    let mut witness = None;
    if foreground {
        command.process_group(0);
    } else {
        // Until both have started, only mise's other threads or a later
        // unblocking take these, so none is lost in between.
        pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&witness::forwarded_set()), None)?;
        witness = witness::Witness::start()
            .inspect_err(|err| {
                debug!("signals to the process group may reach the command twice: {err}");
            })
            .ok();
        if let Some(witness) = &witness {
            witness.reset_before(command);
        }
    }
    // SAFETY: only async-signal-safe calls; any foreground terminal fd stays
    // open until the command has started.
    unsafe {
        command.pre_exec(move || {
            let taken = foreground_fd.map(|fd| {
                // SIGTTOU is already blocked from the parent while the child's
                // new group takes the terminal.
                rustix::termios::tcsetpgrp(BorrowedFd::borrow_raw(fd), rustix::process::getpid())
            });
            pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&original_mask), None)?;
            if let Some(taken) = taken {
                taken?;
            }
            Ok(())
        });
    }
    let spawned = command.spawn();
    let mut mask = original_mask;
    mask.add(Signal::SIGTTOU);
    pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&mask), None)?;
    let child = match spawned {
        Ok(child) => child,
        Err(err) => {
            handle.close();
            return Ok(Err(err));
        }
    };
    let pid = rustix::process::Pid::from_child(&child);
    if let Some(tty) = terminal.as_ref().filter(|tty| tty.is_foreground()) {
        // Also here, as a shell does, in case the child has not yet.
        let _ = rustix::termios::tcsetpgrp(tty.fd.as_fd(), pid);
    }
    let tty = terminal.as_ref().and_then(|tty| tty.fd.try_clone().ok());
    // Held to look at the command's stops, or to continue it with the witness.
    let stops = std::sync::Arc::new(std::sync::Mutex::new(()));
    let command_stops = stops.clone();
    let witness_pid = witness.as_ref().map(witness::Witness::pid);
    let forward = std::thread::spawn(move || {
        let mut ttou = SigSet::empty();
        ttou.add(Signal::SIGTTOU);
        let _ = pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&ttou), None);
        while !signals.is_closed() {
            let mut received: Vec<_> = signals.wait().map(|info| info.si_signo).collect();
            if let Some(witness) = &mut witness
                && !received.is_empty()
            {
                received = witness.sent_to_mise_alone(received, pid, &stops, || {
                    witness::deliver_pending();
                    signals.pending().map(|info| info.si_signo).collect()
                });
            }
            for signal in received {
                // A shell continuing mise's job, as `fg` or `bg` does,
                // continues the command's group too, and in the foreground
                // hands it the terminal.
                if signal == SIGCONT
                    && let Some(tty) = &tty
                    && rustix::termios::tcgetpgrp(tty).ok() == Some(rustix::process::getpgrp())
                {
                    let _ = rustix::termios::tcsetpgrp(tty, pid);
                }
                let Some(signal) = rustix::process::Signal::from_named_raw(signal) else {
                    continue;
                };
                let _ = if foreground {
                    // The whole group, so worker processes get it too.
                    rustix::process::kill_process_group(pid, signal)
                } else {
                    rustix::process::kill_process(pid, signal)
                };
            }
        }
    });
    let waited = wait_without_reaping(pid, terminal.as_ref(), witness_pid, &command_stops);
    handle.close();
    let _ = forward.join();
    let mut child = child;
    let status = child.wait();
    if let Some(tty) = &terminal
        && tty.was_foreground
    {
        let _ = rustix::termios::tcsetpgrp(tty.fd.as_fd(), rustix::process::getpgrp());
    }
    waited?;
    Ok(Ok(status?))
}

/// The terminal on mise's stdin, if any.
#[cfg(nix_store)]
struct Terminal {
    fd: std::os::fd::OwnedFd,
    /// Whether mise's group had the terminal when the command started, and
    /// so takes it back when the command ends.
    was_foreground: bool,
}

#[cfg(nix_store)]
impl Terminal {
    fn open() -> Option<Self> {
        use std::os::fd::AsFd;
        let stdin = std::io::stdin();
        if !rustix::termios::isatty(&stdin) {
            return None;
        }
        let fd = stdin.as_fd().try_clone_to_owned().ok()?;
        let mut tty = Self {
            fd,
            was_foreground: false,
        };
        tty.was_foreground = tty.is_foreground();
        Some(tty)
    }

    /// Whether mise's own group has the terminal now.
    fn is_foreground(&self) -> bool {
        rustix::termios::tcgetpgrp(&self.fd).ok() == Some(rustix::process::getpgrp())
    }
}

/// Wait until the command exits, leaving it to be reaped. When it stops, as
/// a job stops on a suspend key or on reading the terminal from the
/// background, mise stops too, with the terminal back in its group; when
/// mise is continued, the command is continued, in the foreground if mise is.
/// When the whole group was stopped, mise was stopped with it already, and
/// may have been continued since, so it does not stop again.
#[cfg(nix_store)]
fn wait_without_reaping(
    pid: rustix::process::Pid,
    terminal: Option<&Terminal>,
    witness: Option<rustix::process::Pid>,
    stops: &std::sync::Mutex<()>,
) -> std::io::Result<()> {
    use rustix::process::{Signal, WaitId, WaitIdOptions, waitid};
    loop {
        let status = match waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::STOPPED | WaitIdOptions::NOWAIT,
        ) {
            Err(rustix::io::Errno::INTR) => continue,
            Err(err) => return Err(err.into()),
            Ok(status) => status,
        };
        let Some(status) = status.filter(|status| status.stopped()) else {
            return Ok(());
        };
        // SIGSTOP may be for the whole group, and the witness stop a moment
        // after the command. Deciding too early could have mise stop itself
        // after it was already continued.
        let since = std::time::Instant::now();
        let grace = match witness {
            Some(_) if status.stopping_signal() == Some(Signal::STOP.as_raw()) => {
                std::time::Duration::from_millis(50)
            }
            _ => std::time::Duration::ZERO,
        };
        let stop_too = loop {
            {
                let _stops = stops.lock().unwrap();
                let stopped = WaitIdOptions::STOPPED | WaitIdOptions::NOHANG;
                let status = waitid(WaitId::Pid(pid), stopped | WaitIdOptions::NOWAIT);
                if !status.is_ok_and(|status| status.is_some()) {
                    // Continued since, or ended, which can be an error here.
                    break false;
                }
                let group = witness.is_some_and(witness::is_stopped);
                if group || since.elapsed() >= grace {
                    // Take this stop, leaving any exit to be reaped later.
                    let _ = waitid(WaitId::Pid(pid), stopped);
                    break !group;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        if !stop_too {
            continue;
        }
        let foreground =
            terminal.filter(|tty| rustix::termios::tcgetpgrp(&tty.fd).ok() == Some(pid));
        if let Some(tty) = foreground {
            let _ = rustix::termios::tcsetpgrp(&tty.fd, rustix::process::getpgrp());
        }
        // Returns once mise's shell continues it.
        let _ = rustix::process::kill_process(rustix::process::getpid(), Signal::STOP);
        if let Some(tty) = terminal.filter(|tty| tty.is_foreground()) {
            let _ = rustix::termios::tcsetpgrp(&tty.fd, pid);
        }
        let _ = rustix::process::kill_process_group(pid, Signal::CONT);
    }
}

#[cfg(nix_store)]
pub(super) fn exit_status(status: std::process::ExitStatus) -> Result<()> {
    use std::os::unix::process::ExitStatusExt;
    if !status.success() {
        let code = status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(1));
        return Err(crate::request_exit(code));
    }
    Ok(())
}

#[cfg(all(test, nix_store))]
mod tests {
    use super::*;

    const LOG: &str = "MISE_TEST_SUPERVISED_LOG";

    /// Run this test binary again, for one of the two ignored tests below.
    fn this_binary(test: &str, log: &std::path::Path) -> std::process::Command {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--ignored", "--exact", "--nocapture"])
            .arg(format!("cli::nix::tests::{test}"))
            .env(LOG, log)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null());
        cmd
    }

    /// Stands in for mise in `group_signals_reach_the_command_once`.
    #[test]
    #[ignore = "run by group_signals_reach_the_command_once"]
    fn supervising_process() {
        let Some(log) = std::env::var_os(LOG) else {
            return;
        };
        let mut cmd = this_binary("supervised_command", log.as_ref());
        supervise(&mut cmd).unwrap().unwrap();
    }

    /// Stands in for the command: logs each signal at once, so that a second
    /// delivery cannot merge with a pending first one. SIGTERM ends it.
    #[test]
    #[ignore = "run by group_signals_reach_the_command_once"]
    fn supervised_command() {
        use signal_hook::consts::{SIGINT, SIGTERM, SIGUSR1, SIGUSR2};
        use std::io::Write;
        let Some(log) = std::env::var_os(LOG) else {
            return;
        };
        let mut log = std::fs::File::options().append(true).open(log).unwrap();
        let mut signals =
            signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGUSR1, SIGUSR2]).unwrap();
        writeln!(log, "started").unwrap();
        for signal in signals.forever() {
            let name = signal_hook::low_level::signal_name(signal).unwrap();
            writeln!(log, "{name}").unwrap();
            if signal == SIGTERM {
                return;
            }
        }
    }

    #[test]
    fn group_signals_reach_the_command_once() {
        use rustix::process::{Pid, Signal, kill_process, kill_process_group};
        use std::os::unix::process::CommandExt;
        use std::time::{Duration, Instant};
        let log = tempfile::NamedTempFile::new().unwrap();
        let mut mise = this_binary("supervising_process", log.path())
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = Pid::from_child(&mise);
        let mut expected = vec!["started"];
        let read = || std::fs::read_to_string(log.path()).unwrap();
        let wait_for = |expected: &[&str]| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while read().lines().count() < expected.len() {
                if Instant::now() > deadline {
                    let _ = kill_process_group(pid, Signal::KILL);
                    panic!("expected {expected:?}, got {:?}", read());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        wait_for(&expected);
        for _ in 0..10 {
            kill_process_group(pid, Signal::USR1).unwrap();
            expected.push("SIGUSR1");
            wait_for(&expected);
            // Sent to mise alone, so passed on. The first also shows that
            // mise is done with the one before, which the second could
            // otherwise merge with.
            for (signal, name) in [(Signal::USR2, "SIGUSR2"), (Signal::USR1, "SIGUSR1")] {
                kill_process(pid, signal).unwrap();
                expected.push(name);
                wait_for(&expected);
            }
            kill_process_group(pid, Signal::INT).unwrap();
            expected.push("SIGINT");
            wait_for(&expected);
        }
        // Only mise is stopped, so its copies of two group signals merge. The
        // one it does not account for must not cost a later signal to it.
        let pause = || std::thread::sleep(Duration::from_millis(30));
        kill_process(pid, Signal::STOP).unwrap();
        pause();
        for _ in 0..2 {
            kill_process_group(pid, Signal::USR1).unwrap();
            expected.push("SIGUSR1");
            wait_for(&expected);
        }
        kill_process(pid, Signal::CONT).unwrap();
        for (signal, name) in [(Signal::USR2, "SIGUSR2"), (Signal::USR1, "SIGUSR1")] {
            kill_process(pid, signal).unwrap();
            expected.push(name);
            wait_for(&expected);
        }
        // The whole group is stopped and only mise continued: mise continues
        // the command and does not stop again itself.
        for _ in 0..3 {
            kill_process_group(pid, Signal::STOP).unwrap();
            pause();
            kill_process(pid, Signal::CONT).unwrap();
            kill_process(pid, Signal::USR2).unwrap();
            expected.push("SIGUSR2");
            wait_for(&expected);
        }
        kill_process(pid, Signal::TERM).unwrap();
        expected.push("SIGTERM");
        assert!(mise.wait().unwrap().success());
        assert_eq!(read().lines().collect::<Vec<_>>(), expected);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn supervise_restores_child_sigttou_mask_without_tty() -> Result<()> {
        use std::process::{Command, Stdio};
        let tmp = tempfile::NamedTempFile::new()?;
        let out = tmp.reopen()?;
        let mut cmd = Command::new("cat");
        cmd.arg("/proc/self/status")
            .stdin(Stdio::null())
            .stdout(Stdio::from(out))
            .stderr(Stdio::null());
        let status = supervise(&mut cmd)??;
        assert!(status.success());
        let status_text = std::fs::read_to_string(tmp.path())?;
        let sig_blk = status_text
            .lines()
            .find_map(|line| line.strip_prefix("SigBlk:"))
            .expect("SigBlk line in /proc/self/status")
            .trim();
        let blocked = u64::from_str_radix(sig_blk, 16)?;
        let ttou_bit = 1u64 << (nix::libc::SIGTTOU as u32 - 1);
        assert_eq!(
            blocked & ttou_bit,
            0,
            "child inherited blocked SIGTTOU (SigBlk={sig_blk})"
        );
        Ok(())
    }
}
