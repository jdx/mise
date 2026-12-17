use eyre::Result;

/// [experimental] Build a local flake package from the signed Nix cache
///
/// Prints the absolute path of a private copy that remains available after
/// mise exits. Each invocation creates a fresh copy. Requires a trusted flake
/// on Linux or macOS. Missing outputs must be available from cache.nixos.org
/// on first use. No local builders, hooks or result links are used.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise flake build", help = "Get the default package"),
    example(
        "mise flake build .#zlib --output dev",
        help = "Get the development output"
    )
)]
pub(super) struct Build {
    /// Local directory with an optional #name (defaults to the nearest flake)
    #[usage(value_name = "FLAKE")]
    reference: Option<String>,

    /// Select one derivation output (defaults to out or the sole output)
    #[usage(long, value_name = "NAME")]
    output: Option<String>,
}

impl Build {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn run(self) -> Result<()> {
        let config = crate::config::Config::get().await?;
        let path = crate::backend::nix_flake::build(
            config,
            self.reference.unwrap_or_default(),
            self.output,
        )
        .await?;
        miseprintln!("{}", path.display());
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) async fn run(self) -> Result<()> {
        eyre::bail!("building Nix flake packages requires Linux or macOS")
    }
}
