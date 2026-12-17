use eyre::Result;

/// [experimental] Run a command inside a trusted local flake development shell
///
/// Trust the project before running it. The first run fetches signed cached
/// inputs. Later runs can verify them offline. The sandbox runs stdenv setup
/// and skips shellHook. The command gets a temporary home and no network.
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
    example("mise flake develop .#ci -- jq --version", help = "Use the ci shell")
)]
pub(super) struct Develop {
    /// Local directory with an optional #name (defaults to the nearest flake)
    #[usage(value_name = "FLAKE")]
    reference: Option<String>,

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
            )
            .await?,
        )
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) async fn run(self) -> Result<()> {
        eyre::bail!("running Nix development commands requires Linux or macOS")
    }
}
