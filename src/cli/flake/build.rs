use eyre::Result;

/// [experimental] Build a local flake package using the signed Nix cache
///
/// Like Nix, mise installs what the signed cache has and builds the rest in a
/// sandbox with no network, credentials or home directory: Bubblewrap on
/// Linux, Seatbelt on macOS. It lists
/// what it will download and build first. Uncached fixed outputs, such as
/// source tarballs, are downloaded over HTTPS and checked against their pinned
/// hashes. Use --no-build or nix.local_builds = false to only substitute.
/// Offline, an earlier local build is verified and reused without building.
///
/// Prints the absolute path of a private copy that remains available after
/// mise exits. On supported Linux filesystems and on macOS, repeated builds
/// of a cached output verify and reuse a signed copy. Changes to a retained
/// copy stop the build. When the host has labeled the copy so it cannot be
/// verified (macOS provenance, an SELinux label), the build makes a fresh
/// copy at a new path instead, and the labeled one is never used. Requires a
/// trusted flake on Linux or macOS. No hooks or result links are used.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise flake build", help = "Get the default package"),
    example(
        "mise flake build '.#zlib' --output dev",
        help = "Get the development output"
    )
)]
pub(super) struct Build {
    #[usage(flatten)]
    source: super::Source,

    /// Select one output instead of the package’s default output
    #[usage(long, value_name = "NAME")]
    output: Option<String>,

    #[usage(flatten)]
    approvals: Approvals,
}

/// Builder and input permissions shared by packages and applications.
#[derive(Debug, usage_rs::Args)]
pub(super) struct Approvals {
    /// Only use the signed cache: fail, naming what is missing, instead of
    /// building it. Same as nix.local_builds = false or Nix's --max-jobs 0
    #[usage(long)]
    pub(super) no_build: bool,

    /// Allow local builds to use one independently verified shallow
    /// Git tree. Repeat root=SRI,url=HTTPS,rev=SHA1,lastModified=SECONDS,narHash=SRI
    /// for each tree the selection demands (up to 32). All evaluated code
    /// can read these trees. Repeat the exact grants for offline replay.
    #[usage(long, value_name = "PIN", conflicts = ["no_build", "public_go_module", "go_vendor", "go_toolchain"])]
    allow_shallow_git: Vec<String>,

    /// For local builds, allow this exact public Go module and version
    /// to be sent to proxy.golang.org for a missing gomod2nix input
    /// or a missing --go-vendor input (.mod and .zip files).
    /// Repeat for each public module and repeat the approvals offline.
    /// Never supply private names. The only redirect followed is the
    /// proxy's own HTTPS hop to its storage.googleapis.com bucket. No fallback
    /// to Go or Git.
    #[usage(long, value_name = "MODULE@VERSION", conflicts = ["no_build"])]
    public_go_module: Vec<String>,

    /// With --go-vendor, approve sending ALL module names and versions in
    /// the snapshot's root go.sum to proxy.golang.org, including go.mod-only
    /// entries. Never use this for private modules. First review every line
    /// of go.sum in the selected flake root. From that directory, run
    /// sha256sum go.sum (on macOS, shasum -a 256 go.sum) and supply its
    /// 64 hex digits.
    /// Repeat that reviewed digest offline. Do not compute it inline or
    /// combine it with --public-go-module.
    #[usage(long, value_name = "SHA256", requires = "go_vendor", var_max = 1)]
    public_go_sum: Vec<String>,

    /// On Linux, allow vendoring only this exact /nix/store/...-go-modules.drv
    /// after a signed cache 404. Requires local builds, --go-toolchain and
    /// either --public-go-module for every version or --public-go-sum.
    /// Repeat all approvals for offline reuse.
    #[usage(long, value_name = "DRV", conflicts = ["no_build"])]
    go_vendor: Option<String>,

    /// Authorize the signed Go store path declared by --go-vendor.
    /// Its bin/go runs offline in Bubblewrap against verified module files.
    #[usage(long, value_name = "STORE_PATH", conflicts = ["no_build"])]
    go_toolchain: Option<String>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl From<Approvals> for crate::backend::nix_flake::BuildOptions {
    fn from(args: Approvals) -> Self {
        Self {
            build_local: crate::backend::nix_flake::local_builds_enabled(args.no_build),
            allow_shallow_git: args.allow_shallow_git,
            public_go_module: args.public_go_module,
            public_go_sum: args.public_go_sum.into_iter().next(),
            go_vendor: args.go_vendor,
            go_toolchain: args.go_toolchain,
        }
    }
}

impl Build {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn run(self) -> Result<()> {
        let config = crate::config::Config::get().await?;
        let path = crate::backend::nix_flake::build(
            config,
            self.source.request(self.approvals.no_build)?,
            self.output,
            self.approvals.into(),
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

#[test]
fn explicit_go_vendor_flags() {
    use crate::cli::{Cli, Commands};
    let argv = [
        "mise",
        "flake",
        "build",
        ".#demo",
        "--go-vendor",
        "vendor.drv",
        "--go-toolchain",
        "toolchain",
        "--public-go-module",
        "example.org/demo@v1.0.0",
        "--public-go-module",
        "example.org/lib@v1.1.0",
    ]
    .map(std::ffi::OsStr::new);
    let Some(Commands::Flake(flake)) = Cli::parse_from_argv(&argv).unwrap().command else {
        panic!("expected flake");
    };
    let super::Command::Build(args) = flake.command else {
        panic!("expected build");
    };
    assert!(!args.approvals.no_build);
    assert_eq!(args.approvals.go_vendor.as_deref(), Some("vendor.drv"));
    assert_eq!(args.approvals.go_toolchain.as_deref(), Some("toolchain"));
    assert_eq!(
        args.approvals.public_go_module,
        ["example.org/demo@v1.0.0", "example.org/lib@v1.1.0"]
    );
}

#[test]
fn shallow_git_flags_preserve_independent_pins() {
    use crate::cli::{Cli, Commands};
    let argv = [
        "mise",
        "flake",
        "build",
        ".#demo",
        "--allow-shallow-git",
        "root=a,url=b,rev=c,lastModified=1,narHash=d=",
        "--allow-shallow-git",
        "root=a,url=e,rev=f,lastModified=2,narHash=g=",
    ]
    .map(std::ffi::OsStr::new);
    let Some(Commands::Flake(flake)) = Cli::parse_from_argv(&argv).unwrap().command else {
        panic!("expected flake")
    };
    let super::Command::Build(args) = flake.command else {
        panic!("expected build")
    };
    assert_eq!(
        args.approvals.allow_shallow_git,
        [
            "root=a,url=b,rev=c,lastModified=1,narHash=d=",
            "root=a,url=e,rev=f,lastModified=2,narHash=g=",
        ]
    );
    assert!(!args.approvals.no_build && args.approvals.public_go_module.is_empty());
}

#[test]
fn reviewed_sum_option() {
    use crate::cli::{Cli, Commands};
    let digest = "a1".repeat(32);
    let argv = [
        "mise",
        "flake",
        "build",
        "--go-vendor",
        "vendor.drv",
        "--go-toolchain",
        "tool",
        "--public-go-sum",
        &digest,
    ]
    .map(std::ffi::OsStr::new);
    let Some(Commands::Flake(flake)) = Cli::parse_from_argv(&argv).unwrap().command else {
        panic!("expected flake");
    };
    let super::Command::Build(args) = flake.command else {
        panic!("expected build")
    };
    assert_eq!(args.approvals.public_go_sum, [digest.as_str()]);
    let mut duplicate = argv.to_vec();
    duplicate.extend_from_slice(&argv[7..]);
    assert!(Cli::parse_from_argv(&duplicate).is_err());
    assert!(args.approvals.public_go_module.is_empty());
}
