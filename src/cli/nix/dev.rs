use jdx_err::Result;

/// [experimental] Run a command inside a trusted local flake development shell
///
/// Trust the project before running it. The first run fetches signed cached
/// inputs. Later runs can verify them offline. The sandbox runs stdenv setup
/// and skips shellHook by default. The command gets a temporary home and no network.
///
/// Only the flake's shell applies. A mise.toml next to the flake does not
/// change it: its [tools] and [env] are not added, even when mise starts from
/// a mise environment, and its locked [packages] are added only with
/// --with-packages. The other way round, mise exec, mise run and mise env
/// use the flake only when given --flake or if mise.toml selects it with [flake],
/// which activation uses too.
/// mise.lock and flake.lock are separate, and updating one never rewrites
/// the other.
///
/// Like nix develop, mise installs the inputs the signed cache has and builds
/// the rest in a sandbox with no network, credentials or home directory:
/// Bubblewrap on Linux, Seatbelt on macOS. The shell derivation itself is
/// never built. mise lists what it will download and build first. Uncached
/// fixed outputs, such as source tarballs, are downloaded over HTTPS and
/// checked against their pinned hashes. For those mise cannot download itself,
/// such as npm dependencies, their own builder runs in the sandbox with network
/// access, and its result is checked too. Later runs, including offline,
/// verify and reuse the result. Use --no-build or nix.local_builds = false to
/// only substitute: a missing input then fails and is named.
///
/// Go modules that no cache has come from proxy.golang.org, which learns their
/// names, unless GOPRIVATE, GONOPROXY or GOPROXY say otherwise. To allow only
/// modules that you reviewed, use --public-go-module for each exact version, or
/// --public-go-sum for all in the root go.sum. Repeat these options offline.
///
/// On Linux, --shell-hook runs the flake's shellHook as Bash code after setup.
/// Review it first. It can read project files and stdin, change the
/// command's environment or exit before the command runs, even with status 0.
///
/// Linux uses Bubblewrap. By default the whole checkout is read-only, including
/// untracked files and Git metadata. macOS uses Seatbelt with no live checkout
/// or stdin. Use an executable name on the shell PATH on macOS. Output is
/// buffered until exit. The shell and its inputs must support relocation.
///
/// On either platform, use --snapshot to give setup and the command a fresh
/// writable copy of the evaluated flake source. Changes disappear on exit.
/// This option does not enable the hook.
///
/// Git snapshots use tracked files with local edits, excluding .git and
/// untracked files. A path: source can include both. The working directory must
/// exist in the snapshot. The limit is 16,384 files, directories and links combined.
/// On Linux above 512 entries, Bubblewrap needs --tmp-overlay support and a private
/// tmpfs at /run/user/UID with enough space to leave half its capacity free.
/// Links must resolve within the snapshot. Killing mise can leave a private
/// input copy in that directory.
/// If the snapshot cannot be used, mise stops without mounting the checkout.
///
/// On macOS, all snapshot links must resolve within the selected files and
/// names must be preserved by the scratch volume. Leave room for the copy.
///
/// On macOS, mise prints the private scratch directory to stderr by default
/// before setup. If a run is interrupted, first confirm that mise and all its
/// children have stopped. Remove only the directory printed for that run.
/// If you cannot identify it, leave it in place.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise nix dev -- cc --version", help = "Use the default shell"),
    example("mise nix dev '.#ci' -- jq --version", help = "Use the ci shell"),
    example(
        "mise nix dev --snapshot -- make test",
        help = "Run tests with disposable project files"
    ),
    example(
        "mise nix dev --shell-hook '.#ci' -- cc --version",
        help = "Run the reviewed ci hook first on Linux"
    ),
    example(
        "mise nix dev --snapshot --no-build -- cargo test",
        help = "Build nothing, and fail if an input would have to be built"
    ),
    example(
        "mise nix dev --snapshot --public-go-module github.com/pkg/errors@v0.9.1 -- go build",
        help = "Allow only one reviewed public Go module download"
    )
)]
pub(super) struct Dev {
    #[usage(flatten)]
    source: super::Source,

    /// Never build: use the signed cache, and fail, naming what is missing. Like
    /// nix.local_builds = false. To evaluate the flake, mise still downloads
    /// pinned sources if it can check their contents, from hosts that the
    /// flake's code chooses
    #[usage(long)]
    no_build: bool,

    /// For local builds, allow only this exact public Go module and version
    /// to be sent to proxy.golang.org for a missing shell input, such as a
    /// gomod2nix module (.zip file). A buildGoModule package can't be built
    /// with this option. Repeat for each public module and
    /// repeat the approvals offline. Never supply private names. The only
    /// redirect followed is the proxy's own HTTPS hop to its
    /// storage.googleapis.com bucket. No fallback to Go or Git
    #[usage(long, value_name = "MODULE@VERSION", conflicts = ["no_build"])]
    public_go_module: Vec<String>,

    /// Approve sending ALL module names and versions in the snapshot's
    /// root go.sum to proxy.golang.org, including go.mod-only entries.
    /// Only versions a missing shell input needs are downloaded. Never use
    /// this for private modules. First review every line of go.sum in the
    /// selected flake root. From that directory, run sha256sum go.sum (on
    /// macOS, shasum -a 256 go.sum) and supply its 64 hex digits. Repeat that reviewed digest offline. Do not
    /// compute it inline or combine it with --public-go-module
    #[usage(long, value_name = "SHA256", conflicts = ["no_build", "public_go_module"], var_max = 1)]
    public_go_sum: Vec<String>,

    /// Run the trusted shellHook before this command (Linux only)
    #[usage(long)]
    shell_hook: bool,

    /// Run in a writable copy of the flake source and discard changes on exit
    #[usage(long)]
    snapshot: bool,

    /// Mount the installed, locked Nix [packages] from this flake's mise.toml
    /// read-only for pkg-config and CMake (Linux only, no snapshot or hook)
    #[usage(long)]
    with_packages: bool,

    /// Executable and its arguments
    #[usage(double_dash = "required", required = true, value_name = "COMMAND")]
    command: Vec<String>,
}

impl Dev {
    #[cfg(nix_store)]
    pub(super) async fn run(self) -> Result<()> {
        let config = crate::config::Config::get().await?;
        super::exit_status(
            crate::backend::nix_flake::develop(
                config,
                self.source.request(self.no_build)?,
                self.command,
                crate::backend::nix_flake::DevelopOptions {
                    build_local: crate::backend::nix_flake::local_builds_enabled(self.no_build),
                    rebuild: false,
                    with_packages: self.with_packages,
                    shell_hook: self.shell_hook,
                    snapshot: self.snapshot,
                },
                crate::backend::nix_flake::GoApprovals {
                    public_go_module: self.public_go_module,
                    public_go_sum: self.public_go_sum.into_iter().next(),
                },
            )
            .await?,
        )
    }

    #[cfg(not(nix_store))]
    pub(super) async fn run(self) -> Result<()> {
        jdx_err::bail!(
            "running Nix development commands requires mise's Nix backend (Linux or macOS, built with the `nix` feature)"
        )
    }
}

#[test]
fn develop_options_require_flags_before_the_command() {
    use crate::cli::{Cli, Commands};

    fn parse(args: &[&str]) -> Dev {
        let argv: Vec<_> = args.iter().map(std::ffi::OsStr::new).collect();
        let Some(Commands::Nix(nix)) = Cli::parse_from_argv(&argv).unwrap().command else {
            panic!("expected nix");
        };
        let super::Command::Dev(develop) = nix.command else {
            panic!("expected develop");
        };
        develop
    }

    let default = parse(&[
        "mise",
        "nix",
        "dev",
        "--",
        "tool",
        "--shell-hook",
        "--snapshot",
        "--build-import",
        "--large-eval",
    ]);
    assert!(!default.source.large_eval);
    assert!(!default.shell_hook);
    assert!(!default.snapshot);
    assert!(default.source.build_import.is_empty());
    assert_eq!(
        default.command,
        [
            "tool",
            "--shell-hook",
            "--snapshot",
            "--build-import",
            "--large-eval"
        ]
    );

    // develop is the same command, as in jdix.
    let alias = parse(&["mise", "nix", "develop", "--snapshot", "--", "tool"]);
    assert!(alias.snapshot);
    assert_eq!(alias.command, ["tool"]);

    let cached = parse(&["mise", "nix", "dev", "--no-build", "--", "tool"]);
    assert!(cached.no_build);
    assert!(!default.no_build);

    let copy = parse(&["mise", "nix", "dev", "--snapshot", "--", "tool"]);
    assert!(copy.source.build_import.is_empty());
    assert!(copy.snapshot);
    assert!(!copy.shell_hook);

    let explicit = parse(&[
        "mise",
        "nix",
        "dev",
        "--shell-hook",
        "--snapshot",
        "--large-eval",
        ".#ci",
        "--",
        "tool",
    ]);
    assert!(explicit.source.large_eval);
    assert!(explicit.shell_hook);
    assert!(explicit.snapshot);
    assert_eq!(explicit.source.reference.as_deref(), Some(".#ci"));
    assert_eq!(explicit.command, ["tool"]);

    let mixed = parse(&[
        "mise",
        "nix",
        "dev",
        "--with-packages",
        "--build-import",
        "/nix/store/00000000000000000000000000000000-generator.drv^dev",
        "--",
        "tool",
    ]);
    assert!(mixed.with_packages);
    assert_eq!(mixed.source.build_import.len(), 1);
    let plain = parse(&["mise", "nix", "dev", "--", "tool", "--with-packages"]);
    assert!(!plain.with_packages);
    assert_eq!(plain.command, ["tool", "--with-packages"]);
    assert!(plain.public_go_module.is_empty() && plain.public_go_sum.is_empty());
}

#[test]
fn develop_takes_the_reviewed_go_approvals_of_build() {
    use crate::cli::{Cli, Commands};

    fn parse(args: &[&str]) -> Option<Dev> {
        let argv: Vec<_> = args.iter().map(std::ffi::OsStr::new).collect();
        let Some(Commands::Nix(nix)) = Cli::parse_from_argv(&argv).ok()?.command else {
            panic!("expected nix");
        };
        let super::Command::Dev(develop) = nix.command else {
            panic!("expected develop");
        };
        Some(develop)
    }

    let modules = parse(&[
        "mise",
        "nix",
        "dev",
        "--public-go-module",
        "example.org/demo@v1.0.0",
        "--public-go-module",
        "example.org/lib@v1.1.0",
        ".#go",
        "--",
        "go",
        "--public-go-module",
    ])
    .unwrap();
    assert_eq!(
        modules.public_go_module,
        ["example.org/demo@v1.0.0", "example.org/lib@v1.1.0"]
    );
    assert_eq!(modules.source.reference.as_deref(), Some(".#go"));
    assert_eq!(modules.command, ["go", "--public-go-module"]);

    let digest = "ab".repeat(32);
    let sum = parse(&["mise", "nix", "dev", "--public-go-sum", &digest, "--", "go"]).unwrap();
    assert_eq!(sum.public_go_sum, std::slice::from_ref(&digest));

    for conflicting in [
        &[
            "--no-build",
            "--public-go-module",
            "example.org/demo@v1.0.0",
        ][..],
        &["--no-build", "--public-go-sum", &digest],
        &[
            "--public-go-module",
            "example.org/demo@v1.0.0",
            "--public-go-sum",
            &digest,
        ],
        &["--public-go-sum", &digest, "--public-go-sum", &digest],
    ] {
        let mut argv = vec!["mise", "nix", "dev"];
        argv.extend_from_slice(conflicting);
        argv.extend(["--", "go"]);
        assert!(parse(&argv).is_none(), "{conflicting:?}");
    }
}
