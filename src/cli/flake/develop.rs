use eyre::Result;

/// [experimental] Run a command inside a trusted local flake development shell
///
/// Linux only. Requires Bubblewrap and signed cached build inputs. The first
/// run fetches missing inputs. Later runs can verify them offline. The sandbox
/// exposes the whole checkout read-only, including untracked files and Git
/// metadata. The command gets a temporary home and no network. This runs
/// stdenv setup and skips shellHook. Trust the project before running it.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise flake develop -- cc --version", help = "Use the default shell"),
    example(
        "mise flake develop .#ci -- jq .version package.json",
        help = "Use the ci shell"
    )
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
    #[cfg(target_os = "linux")]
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

    #[cfg(not(target_os = "linux"))]
    pub(super) async fn run(self) -> Result<()> {
        eyre::bail!("running Nix development commands requires Linux")
    }
}
