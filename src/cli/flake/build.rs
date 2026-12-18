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

    /// Select one output instead of the package’s default output
    #[usage(long, value_name = "NAME")]
    output: Option<String>,

    /// On Linux, allow the trusted package builder to run in Bubblewrap
    /// if the signed cache lacks this output. Approve missing build inputs separately.
    /// An initial build requires an online lookup. Repeat with MISE_OFFLINE=1
    /// and --build-local to verify and reuse the pinned output without a network.
    #[usage(long)]
    build_local: bool,

    /// With --build-local, allow this exact public Go module and version
    /// to be sent to proxy.golang.org for a missing gomod2nix input.
    /// Repeat for each public module and repeat the approvals offline.
    /// Never supply private names. No redirects or fallback to Go or Git.
    #[usage(long, value_name = "MODULE@VERSION", requires = "build_local")]
    public_go_module: Vec<String>,

    /// With --build-local, authorize one trusted dependency builder by its
    /// full /nix/store/...drv path on a cache 404 for its own output. Repeat
    /// for each missing build input and repeat offline. Signed outputs still
    /// require every referenced store path in the signed cache.
    #[usage(long, value_name = "DRV", requires = "build_local")]
    build_dependency: Vec<String>,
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
            self.public_go_module,
            self.build_dependency,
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
