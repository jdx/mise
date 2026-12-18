use eyre::Result;

/// [experimental] Run a command inside a trusted local flake development shell
///
/// Trust the project before running it. The first run fetches signed cached
/// inputs. Later runs can verify them offline. The sandbox runs stdenv setup
/// and skips shellHook by default. The command gets a temporary home and no network.
///
/// Only the flake's shell applies. A mise.toml next to the flake does not
/// change it: its [tools] and [env] are not added, even when mise starts from
/// a mise environment, and its locked [packages] are added only with
/// --with-packages. The other way round, mise exec, mise run and activation
/// never use the flake. mise.lock and flake.lock are separate, and updating
/// one never rewrites the other.
///
/// By default every input of the shell must be in the signed cache. A shell
/// that needs the project's own packages or scripts, which only a local build
/// provides, fails and names the missing input. On Linux, --build-local
/// substitutes what the cache has and builds the rest in Bubblewrap, running
/// the inputs' upstream build scripts with no network. Uncached fixed outputs,
/// such as source tarballs, are downloaded over HTTPS and checked against
/// their pinned hashes. Review the shell's inputs first. The first run needs
/// the network. Later runs, including with MISE_OFFLINE=1, recheck the pinned
/// local results without building again.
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
    example("mise flake develop -- cc --version", help = "Use the default shell"),
    example("mise flake develop '.#ci' -- jq --version", help = "Use the ci shell"),
    example(
        "mise flake develop --snapshot -- make test",
        help = "Run tests with disposable project files"
    ),
    example(
        "mise flake develop --shell-hook '.#ci' -- cc --version",
        help = "Run the reviewed ci hook first on Linux"
    ),
    example(
        "mise flake develop --build-local -- cargo test",
        help = "Build reviewed shell inputs the cache lacks on Linux"
    )
)]
pub(super) struct Develop {
    #[usage(flatten)]
    source: super::Source,

    /// Build the shell's inputs that the signed cache lacks in the sandbox and
    /// download uncached fixed outputs by hash (Linux only)
    #[usage(long)]
    build_local: bool,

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

impl Develop {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn run(self) -> Result<()> {
        let config = crate::config::Config::get().await?;
        super::exit_status(
            crate::backend::nix_flake::develop(
                config,
                self.source.into(),
                self.command,
                crate::backend::nix_flake::DevelopOptions {
                    build_local: self.build_local,
                    with_packages: self.with_packages,
                    shell_hook: self.shell_hook,
                    snapshot: self.snapshot,
                },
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
fn develop_options_require_flags_before_the_command() {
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

    let default = parse(&[
        "mise",
        "flake",
        "develop",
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

    let local = parse(&["mise", "flake", "develop", "--build-local", "--", "tool"]);
    assert!(local.build_local);
    assert!(!default.build_local);

    let copy = parse(&["mise", "flake", "develop", "--snapshot", "--", "tool"]);
    assert!(copy.source.build_import.is_empty());
    assert!(copy.snapshot);
    assert!(!copy.shell_hook);

    let explicit = parse(&[
        "mise",
        "flake",
        "develop",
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
        "flake",
        "develop",
        "--with-packages",
        "--build-import",
        "/nix/store/00000000000000000000000000000000-generator.drv^dev",
        "--",
        "tool",
    ]);
    assert!(mixed.with_packages);
    assert_eq!(mixed.source.build_import.len(), 1);
    let plain = parse(&["mise", "flake", "develop", "--", "tool", "--with-packages"]);
    assert!(!plain.with_packages);
    assert_eq!(plain.command, ["tool", "--with-packages"]);
}
