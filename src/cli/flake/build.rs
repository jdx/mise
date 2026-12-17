use eyre::Result;

/// [experimental] Build a local flake package using the signed Nix cache
///
/// Prints the absolute path of a private copy that remains available after
/// mise exits. On supported Linux filesystems, repeated builds verify and
/// reuse a signed copy. Changes to a retained copy stop the build. Requires
/// a trusted flake on Linux or macOS. No hooks or result links are used.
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

    /// On Linux, allow the trusted package builder to run in Bubblewrap
    /// if the signed cache lacks this output. Dependencies must be cached.
    /// An initial build requires an online lookup. Repeat with --build-local
    /// to verify and reuse the same pinned local out build offline.
    #[usage(long)]
    build_local: bool,
}

impl Build {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn run(self) -> Result<()> {
        let config = crate::config::Config::get().await?;
        let path = crate::backend::nix_flake::build(
            config,
            self.reference.unwrap_or_default(),
            self.output,
            self.build_local,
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
