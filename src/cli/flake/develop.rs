use eyre::Result;

/// [experimental] Run a command inside a trusted local flake development shell
///
/// Trust the project before running it. The first run fetches signed cached
/// inputs. Later runs can verify them offline. The sandbox runs stdenv setup
/// and skips shellHook by default. The command gets a temporary home and no network.
///
/// On Linux, --shell-hook runs the flake's shellHook as Bash code after setup.
/// Review it first. It can read the mounted checkout and stdin, change the
/// command's environment or exit before the command runs, even with status 0.
///
/// Linux uses Bubblewrap and exposes the whole checkout read-only, including
/// untracked files and Git metadata. macOS uses Seatbelt with no live checkout
/// or stdin. Use an executable name on the shell PATH. Output is buffered until
/// exit. The shell and its inputs must support relocation.
///
/// On macOS, an interrupted run can leave a private directory under the Nix root
/// (normally ~/.mpkg). Remove only that run's directory after confirming
/// that mise and all its children have stopped.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise flake develop -- cc --version", help = "Use the default shell"),
    example("mise flake develop .#ci -- jq --version", help = "Use the ci shell"),
    example(
        "mise flake develop --shell-hook .#ci -- cc --version",
        help = "Run the reviewed ci hook first on Linux"
    )
)]
pub(super) struct Develop {
    /// Local directory with an optional #name (defaults to the nearest flake)
    #[usage(value_name = "FLAKE")]
    reference: Option<String>,

    /// Run the trusted shellHook before this command (Linux only)
    #[usage(long)]
    shell_hook: bool,

    /// Executable and its arguments
    #[usage(double_dash = "required", required = true, value_name = "COMMAND")]
    command: Vec<String>,
}

impl Develop {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn run(self) -> Result<()> {
        let config = crate::config::Config::get().await?;
        super::exit_status(
            crate::backend::nix_flake::develop(
                config,
                self.reference.unwrap_or_default(),
                self.command,
                self.shell_hook,
            )
            .await?,
        )
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) async fn run(self) -> Result<()> {
        eyre::bail!("running Nix development commands requires Linux or macOS")
    }
}

#[test]
fn shell_hook_requires_a_flag_before_the_command() {
    use crate::cli::{Cli, Commands};

    fn parse(args: &[&str]) -> Develop {
        let argv: Vec<_> = args.iter().map(std::ffi::OsStr::new).collect();
        let Some(Commands::Flake(flake)) = Cli::parse_from_argv(&argv).unwrap().command else {
            panic!("expected flake");
        };
        let super::Command::Develop(develop) = flake.command else {
            panic!("expected develop");
        };
        develop
    }

    let default = parse(&["mise", "flake", "develop", "--", "tool", "--shell-hook"]);
    assert!(!default.shell_hook);
    assert_eq!(default.command, ["tool", "--shell-hook"]);

    let explicit = parse(&[
        "mise",
        "flake",
        "develop",
        "--shell-hook",
        ".#ci",
        "--",
        "tool",
    ]);
    assert!(explicit.shell_hook);
    assert_eq!(explicit.reference.as_deref(), Some(".#ci"));
    assert_eq!(explicit.command, ["tool"]);
}
