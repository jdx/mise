use eyre::Result;

/// [experimental] Run a trusted local flake app from the signed Nix cache
///
/// Selects an app for this host. The first run needs its output and runtime
/// dependencies in cache.nixos.org. Subsequent runs verify the stored objects
/// and signed receipt offline. No builders or shell hooks run. The app runs
/// with your permissions in the current working directory.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise flake run -- --version", help = "Run the default app"),
    example("mise flake run .#demo -- --version", help = "Run a named app")
)]
pub(super) struct Run {
    /// Local directory with an optional #name (defaults to the nearest flake)
    #[usage(value_name = "FLAKE")]
    reference: Option<String>,

    /// Arguments passed directly to the selected executable
    #[usage(double_dash = "required", value_name = "ARGS")]
    args: Vec<String>,
}

impl Run {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn run(self) -> Result<()> {
        let config = crate::config::Config::get().await?;
        let status =
            crate::backend::nix_flake::run(config, self.reference.unwrap_or_default(), self.args)
                .await?;
        super::exit_status(status)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) async fn run(self) -> Result<()> {
        eyre::bail!("running Nix flake apps requires Linux or macOS")
    }
}
