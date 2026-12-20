mod build;
mod develop;
mod resolve;
mod run;

use eyre::Result;
use resolve::Resolve;

/// [experimental] Inspect, build or run a local flake without installing Nix
#[derive(Debug, usage_rs::Args)]
pub(crate) struct Flake {
    #[usage(subcommand)]
    command: Command,
}

#[derive(Debug, usage_rs::Subcommands)]
enum Command {
    Build(build::Build),
    Develop(develop::Develop),
    Resolve(Resolve),
    Run(run::Run),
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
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

impl Flake {
    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            Command::Build(args) => args.run().await,
            Command::Develop(args) => args.run().await,
            Command::Resolve(args) => args.run().await,
            Command::Run(args) => args.run().await,
        }
    }
}

/// Start `command` and wait for it, as a command run in a flake shell's
/// environment: mise stays alive to keep the shell's inputs. The terminal's
/// interrupt reaches the command through its process group, and mise
/// outlives it. A termination signal sent to mise alone, as a service
/// manager or a script sends it to the PID it started, is passed on, since
/// the command would have had that PID had mise replaced itself. The outer
/// error is mise's own; the inner one is the command's failure to start.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn supervise(
    command: &mut std::process::Command,
) -> Result<std::io::Result<std::process::ExitStatus>> {
    use signal_hook::consts::{SIGHUP, SIGTERM, SIGUSR1, SIGUSR2};
    crate::ui::ctrlc::exit_on_ctrl_c(false);
    // Registered before the command starts, so a signal in between is
    // queued for it rather than ending mise.
    let mut signals = signal_hook::iterator::Signals::new([SIGTERM, SIGHUP, SIGUSR1, SIGUSR2])?;
    let handle = signals.handle();
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            handle.close();
            return Ok(Err(err));
        }
    };
    let pid = nix::unistd::Pid::from_raw(child.id() as i32);
    let forward = std::thread::spawn(move || {
        for signal in signals.forever() {
            if let Ok(signal) = nix::sys::signal::Signal::try_from(signal) {
                let _ = nix::sys::signal::kill(pid, signal);
            }
        }
    });
    let status = child.wait();
    handle.close();
    let _ = forward.join();
    Ok(Ok(status?))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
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
