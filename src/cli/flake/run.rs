use eyre::Result;

/// [experimental] Run a trusted local flake app
///
/// Like mise flake build, installs what the signed Nix cache has and builds a
/// missing app in the sandbox, unless --no-build is given. Review the
/// program first. By default the app runs with your permissions in the current
/// directory. No shell hooks run. Repeat the approvals for offline use.
///
/// On macOS, use foreground apps that wait for their workers. A detached
/// worker that closes inherited file descriptors can lose access to its
/// temporary files as soon as the launcher exits.
///
/// On Linux, mise keeps the app files available to descendants that
/// outlive the launcher. The command returns the launcher's exit status.
///
/// On Linux, --sandbox uses Bubblewrap to present the original /nix/store
/// paths inside a private filesystem. The app has no checkout, host
/// environment or network access. It inherits standard input and output.
/// A locally built app runs under the same restrictions with --sandbox,
/// including during offline replay.
/// A sandbox error stops the command without retrying it on the host.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise flake run -- --version", help = "Run the default app"),
    example("mise flake run '.#demo' -- --version", help = "Run a named app")
)]
pub(super) struct Run {
    #[usage(flatten)]
    source: super::Source,

    #[usage(flatten)]
    approvals: super::build::Approvals,

    /// Run in a temporary directory with the original store paths (Linux only)
    #[usage(long)]
    sandbox: bool,

    /// Arguments passed directly to the selected executable
    #[usage(double_dash = "required", value_name = "ARGS")]
    args: Vec<String>,
}

impl Run {
    #[cfg(nix_store)]
    pub(super) async fn run(self) -> Result<()> {
        let config = crate::config::Config::get().await?;
        let status = crate::backend::nix_flake::run(
            config,
            self.source.request(self.approvals.no_build)?,
            self.args,
            self.sandbox,
            self.approvals.into(),
        )
        .await?;
        super::exit_status(status)
    }

    #[cfg(not(nix_store))]
    pub(super) async fn run(self) -> Result<()> {
        eyre::bail!(
            "running Nix flake apps requires mise's Nix backend (Linux or macOS, built with the `nix` feature)"
        )
    }
}

#[cfg(all(test, nix_store, target_os = "linux"))]
#[test]
fn local_app_permissions_end_at_double_dash() {
    use crate::cli::{Cli, Commands};
    let argv = [
        "mise",
        "flake",
        "run",
        ".#demo",
        "--no-build",
        "--",
        "--no-build",
        "app-arg",
        "--sandbox",
    ]
    .map(std::ffi::OsStr::new);
    let Some(Commands::Flake(flake)) = Cli::parse_from_argv(&argv).unwrap().command else {
        panic!()
    };
    let super::Command::Run(run) = flake.command else {
        panic!()
    };
    assert!(run.approvals.no_build && !run.sandbox);
    let options: crate::backend::nix_flake::BuildOptions = run.approvals.into();
    assert!(!options.build_local);
    assert_eq!(run.args, ["--no-build", "app-arg", "--sandbox"]);
}
