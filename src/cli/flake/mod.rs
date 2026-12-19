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
        Ok(self.into())
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl From<Source> for crate::backend::nix_flake::Request {
    fn from(source: Source) -> Self {
        Self {
            reference: source.reference.unwrap_or_default(),
            large_eval: source.large_eval,
            build_import: source.build_import,
        }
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn exit_status(status: std::process::ExitStatus) -> Result<()> {
    use std::os::unix::process::ExitStatusExt;
    if !status.success() {
        let code = status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(1));
        return Err(crate::request_exit(code));
    }
    Ok(())
}
