mod build;
mod dev;
mod eval;
mod lock;
mod run;
mod store;
mod update;

use eyre::Result;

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

#[derive(Debug, usage_rs::Args)]
struct Source {
    /// Local directory with an optional #name (defaults to the nearest flake)
    #[usage(value_name = "FLAKE")]
    reference: Option<String>,

    /// Raise evaluation limits for large nixpkgs expressions. Each attempt
    /// can use over 2 GiB of memory. Trust and build approvals still apply.
    #[usage(long)]
    large_eval: bool,

    /// Allow one generated input during evaluation on Linux. Review the
    /// generator first. If the cache returns 404 its builder can run in
    /// Bubblewrap. Repeat for each /nix/store/...drv^output and supply the
    /// same approvals for offline reuse.
    #[usage(long, value_name = "DRV^OUTPUT")]
    build_import: Vec<String>,
}

#[cfg(nix_store)]
impl Source {
    /// A generated input is built locally on a cache miss, so it follows the
    /// same policy as every other local build.
    fn request(self, no_build: bool) -> Result<crate::backend::nix_flake::Request> {
        use crate::config::Settings;
        eyre::ensure!(
            self.build_import.is_empty() || !no_build && Settings::get().nix.local_builds,
            "--build-import can build its generator locally, which --no-build and nix.local_builds = false disallow"
        );
        Ok(crate::backend::nix_flake::Request {
            reference: self.reference.unwrap_or_default(),
            large_eval: self.large_eval,
            build_import: self.build_import,
            downloads: crate::backend::nix_flake::local_builds_enabled(no_build),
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
/// A signal sent to mise or to mise's group, as a service manager or a
/// script sends it, is passed on once, since the command would have had that
/// PID and group had mise replaced itself. The command is not reaped until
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

#[cfg(nix_store)]
fn supervise_with_ttou_blocked(
    command: &mut std::process::Command,
    original_mask: nix::sys::signal::SigSet,
) -> Result<std::io::Result<std::process::ExitStatus>> {
    use nix::sys::signal::{SigSet, SigmaskHow, Signal, pthread_sigmask};
    use signal_hook::consts::{
        SIGCONT, SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGTSTP, SIGUSR1, SIGUSR2,
    };
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
    use std::os::unix::process::CommandExt;
    let terminal = Terminal::open();
    // Registered before the command starts, so a signal in between is
    // queued for it rather than ending mise.
    let mut signals = signal_hook::iterator::SignalsInfo::<
        signal_hook::iterator::exfiltrator::WithRawSiginfo,
    >::new([
        SIGTERM, SIGHUP, SIGINT, SIGQUIT, SIGTSTP, SIGUSR1, SIGUSR2, SIGCONT,
    ])?;
    let handle = signals.handle();
    let foreground_fd = terminal
        .as_ref()
        .filter(|tty| tty.is_foreground())
        .map(|tty| tty.fd.as_raw_fd());
    let foreground = foreground_fd.is_some();
    if foreground {
        command.process_group(0);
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
    let child = match command.spawn() {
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
    let forward = std::thread::spawn(move || {
        let mut ttou = SigSet::empty();
        ttou.add(Signal::SIGTTOU);
        let _ = pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&ttou), None);
        for info in signals.forever() {
            let signal = info.si_signo;
            if signal == SIGCONT {
                // A shell continuing mise's job, as `fg` or `bg` does,
                // continues the command's group too, and in the foreground
                // hands it the terminal.
                if let Some(tty) = &tty
                    && rustix::termios::tcgetpgrp(tty).ok() == Some(rustix::process::getpgrp())
                {
                    let _ = rustix::termios::tcsetpgrp(tty, pid);
                }
                if foreground {
                    let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::CONT);
                } else {
                    let _ = rustix::process::kill_process(pid, rustix::process::Signal::CONT);
                }
            } else if let Some(sig) = rustix::process::Signal::from_named_raw(signal) {
                if foreground {
                    // The command runs in its own process group; forward to
                    // the whole group so worker processes receive termination.
                    let _ = rustix::process::kill_process_group(pid, sig);
                } else if !matches!(signal, SIGINT | SIGQUIT | SIGTSTP)
                    || !is_kernel_signal(&info)
                    || !is_foreground_tty()
                {
                    // In a shared process group on a foreground terminal,
                    // terminal-generated SIGINT/SIGQUIT/SIGTSTP (kernel origin)
                    // already hit the command; still forward PID-targeted
                    // signals sent via `kill`.
                    let _ = rustix::process::kill_process(pid, sig);
                }
            }
        }
    });
    let waited = wait_without_reaping(pid, terminal.as_ref());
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

/// Whether `info` came from the kernel (e.g. a controlling terminal's
/// Ctrl+C / Ctrl+\ / Ctrl+Z) rather than a process-directed `kill`.
#[cfg(nix_store)]
fn is_kernel_signal(info: &nix::libc::siginfo_t) -> bool {
    #[cfg(target_os = "linux")]
    {
        info.si_code == nix::libc::SI_KERNEL
    }
    #[cfg(target_os = "macos")]
    {
        info.si_pid == 0
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = info;
        false
    }
}

/// Whether mise's process group currently owns a controlling terminal, even
/// when stdin itself was redirected.
#[cfg(nix_store)]
fn is_foreground_tty() -> bool {
    let pgrp = rustix::process::getpgrp();
    let stdout = std::io::stdout();
    if rustix::termios::isatty(&stdout) && rustix::termios::tcgetpgrp(&stdout).ok() == Some(pgrp) {
        return true;
    }
    let stderr = std::io::stderr();
    if rustix::termios::isatty(&stderr) && rustix::termios::tcgetpgrp(&stderr).ok() == Some(pgrp) {
        return true;
    }
    std::fs::File::open("/dev/tty")
        .ok()
        .is_some_and(|tty| rustix::termios::tcgetpgrp(&tty).ok() == Some(pgrp))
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
#[cfg(nix_store)]
fn wait_without_reaping(
    pid: rustix::process::Pid,
    terminal: Option<&Terminal>,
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
        if !status.is_some_and(|status| status.stopped()) {
            return Ok(());
        }
        // Take this stop, leaving any exit to be reaped later.
        let _ = waitid(WaitId::Pid(pid), WaitIdOptions::STOPPED);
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

    #[test]
    fn is_kernel_signal_distinguishes_kill_from_kernel() {
        // SAFETY: zeroed siginfo_t is valid for inspecting si_code / si_pid.
        let mut info: nix::libc::siginfo_t = unsafe { std::mem::zeroed() };
        #[cfg(target_os = "linux")]
        {
            info.si_code = nix::libc::SI_USER;
            assert!(!is_kernel_signal(&info));
            info.si_code = nix::libc::SI_KERNEL;
            assert!(is_kernel_signal(&info));
        }
        #[cfg(target_os = "macos")]
        {
            info.si_pid = 1234;
            assert!(!is_kernel_signal(&info));
            info.si_pid = 0;
            assert!(is_kernel_signal(&info));
        }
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
