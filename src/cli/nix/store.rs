use jdx_err::Result;

#[cfg(nix_store)]
mod system;

/// A build without the `nix` feature keeps these commands, so the docs and
/// `--help` stay the same and a user who switched binaries learns how to
/// finish a setup or teardown instead of seeing an unknown command.
#[cfg(all(nix_platform, not(nix_store)))]
mod system {
    use jdx_err::{Result, bail};

    fn unavailable(command: &str) -> Result<()> {
        bail!(
            "`mise nix store {command}` requires mise's Nix backend (Linux or macOS, built with the `nix` feature). \
             Use a mise built with it to set up, check or tear down /nix/store."
        )
    }

    /// [experimental] Set up a /nix/store of your own, with no relocation
    #[derive(Debug, usage_rs::Args)]
    pub(super) struct Setup {
        /// Print the plan without changing anything
        #[usage(long)]
        pub(super) dry_run: bool,
    }

    impl Setup {
        pub(super) fn run(self) -> Result<()> {
            let _ = self.dry_run;
            unavailable("setup")
        }
    }

    /// [experimental] Remove the /nix/store that `mise nix store setup` created
    #[derive(Debug, usage_rs::Args)]
    pub(super) struct Teardown {
        /// Print the plan without changing anything
        #[usage(long)]
        pub(super) dry_run: bool,
    }

    impl Teardown {
        pub(super) fn run(self) -> Result<()> {
            let _ = self.dry_run;
            unavailable("teardown")
        }
    }

    /// [experimental] Report whether /nix/store is set up and whether mise uses it
    #[derive(Debug, usage_rs::Args)]
    pub(super) struct Status {}

    impl Status {
        pub(super) fn run(self) -> Result<()> {
            unavailable("status")
        }
    }
}

/// [experimental] Clean up and repair mise's Nix store, or set up /nix/store
#[derive(Debug, usage_rs::Args)]
pub(super) struct Store {
    #[usage(subcommand)]
    command: Command,
}

#[derive(Debug, usage_rs::Subcommands)]
enum Command {
    ForgetReceipt(ForgetReceipt),
    Gc(Gc),
    Repair(Repair),
    #[cfg(nix_platform)]
    Setup(system::Setup),
    #[cfg(nix_platform)]
    Status(system::Status),
    #[cfg(nix_platform)]
    Teardown(system::Teardown),
}

impl Store {
    pub(super) fn is_dry_run(&self) -> bool {
        match &self.command {
            Command::Gc(gc) => gc.dry_run,
            #[cfg(nix_platform)]
            Command::Setup(setup) => setup.dry_run,
            #[cfg(nix_platform)]
            Command::Teardown(teardown) => teardown.dry_run,
            _ => false,
        }
    }

    pub(super) fn inherit_dry_run(&mut self, dry_run: bool) {
        match &mut self.command {
            Command::Gc(gc) => gc.dry_run |= dry_run,
            #[cfg(nix_platform)]
            Command::Setup(setup) => setup.dry_run |= dry_run,
            #[cfg(nix_platform)]
            Command::Teardown(teardown) => teardown.dry_run |= dry_run,
            Command::Repair(repair) => repair.dry_run |= dry_run,
            Command::ForgetReceipt(forget) => forget.dry_run |= dry_run,
            #[cfg(nix_platform)]
            Command::Status(_) => {}
        }
    }

    pub(super) fn is_gc(&self) -> bool {
        matches!(self.command, Command::Gc(_))
    }

    pub(super) fn run(self) -> Result<()> {
        match self.command {
            Command::ForgetReceipt(cmd) => cmd.run(),
            Command::Gc(cmd) => cmd.run(),
            Command::Repair(cmd) => cmd.run(),
            #[cfg(nix_platform)]
            Command::Setup(cmd) => cmd.run(),
            #[cfg(nix_platform)]
            Command::Status(cmd) => cmd.run(),
            #[cfg(nix_platform)]
            Command::Teardown(cmd) => cmd.run(),
        }
    }
}

/// [experimental] Reclaim unreferenced signed objects in mise-managed Nix stores
///
/// Only dedicated stores mise created. Requires a reliable clock and
/// exclusive use by registry-aware clients. Does not remove installed tools.
/// A first observation starts seven days of grace. Each run
/// removes up to 32 objects per store. Use --dry-run to count unowned
/// objects before grace and batch limits, without advancing the timer.
///
/// With --now, it removes everything that nothing uses at this moment, without
/// the seven days and the limit. It checks the same as without: installed tools,
/// packages of projects and flake shells keep what they need, and it stops if
/// another mise command or a program in a flake shell is running. Programs that
/// still run from a tool you uninstalled can stop working. It also removes
/// every output of `mise nix build` without an --out-link, even one that was
/// just built, but not those of mise versions that kept no record of them. A
/// tool or an old local build that you want back is downloaded or built again.
/// Use --now --dry-run first to list packages with their sizes, and builds
/// without. Downloads that only flakes used are listed by what needed them, with
/// one total size. If a package is damaged, it only counts the packages.
///
/// Also removes and lists build outputs that nothing used for seven days, what
/// only building a `nix:` tool needed, and the sources and tools that mise kept
/// of old local flake builds. Those are old if nothing used them for seven
/// days, and a build of the same package or shell from other sources was used
/// later or the project's folder is gone. An --out-link to the output keeps them.
/// Flake shells of deleted projects go after seven unused days, and so do
/// downloads that no shell or output needs. With --now, what `mise nix dev` and
/// `mise nix run` downloaded goes too, and programs that still run from the shell
/// of a deleted project can stop working.
///
/// After Nix installs and tool removals, mise also checks eligible stores
/// it created, removing up to eight objects per store per day. Then, and
/// after `mise nix build`, it likewise removes unused build outputs and old
/// local builds. Set MISE_NIX_AUTO_GC=0 to disable automatic cleanup.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise nix store gc --dry-run", help = "Count what could be reclaimed"),
    example(
        "mise nix store gc --now --dry-run",
        help = "List what would go, and the size of the packages"
    ),
    example(
        "mise nix store gc --now",
        help = "Remove them without waiting for 7 days"
    )
)]
struct Gc {
    /// Count unowned objects without removing anything or advancing the timer
    #[usage(short = 'n', long)]
    dry_run: bool,

    /// Remove everything unused now, without waiting for 7 days
    #[usage(long)]
    now: bool,
}

impl Gc {
    fn run(self) -> Result<()> {
        #[cfg(nix_store)]
        return crate::file::run_blocking(move || {
            crate::backend::NixRoot::prune_store(self.dry_run, self.now)
        });
        #[cfg(not(nix_store))]
        let _ = self.now;
        #[cfg(not(nix_store))]
        jdx_err::bail!(
            "Nix store cleanup requires mise's Nix backend (Linux or macOS, built with the `nix` feature)"
        );
    }
}

/// [experimental] Set aside a damaged Nix store object
///
/// Tool installs hard-link files that relocation left unchanged from mise's
/// Nix store, so editing an installed file can change the store object too.
/// mise then refuses the object and names this command. It moves the
/// damaged object out of the store and lists the installs that still share
/// its files. Reinstall each with `mise install --force <tool>@<version>`. The list is kept
/// in the store's runtime/repairs directory, and running the command again
/// prints it, until you remove that file.
///
/// Stop other mise commands first: repair waits for no install or flake
/// workload and fails while one holds the store.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct Repair {
    /// The store path from the error, as /nix/store/... or in mise's store
    #[usage(value_name = "PATH")]
    path: String,

    /// Inherited from the root -n / --dry-run flag.
    #[usage(skip)]
    dry_run: bool,
}

impl Repair {
    fn run(self) -> Result<()> {
        jdx_err::ensure!(
            !self.dry_run,
            "--dry-run is not supported for `mise nix store repair`"
        );
        #[cfg(nix_store)]
        return crate::file::run_blocking(move || {
            crate::backend::NixRoot::repair_store_object(&self.path)
        });
        #[cfg(not(nix_store))]
        jdx_err::bail!(
            "cannot repair {}: the Nix store requires mise's Nix backend (Linux or macOS, built with the `nix` feature)",
            self.path
        );
    }
}

/// [experimental] Forget a cached Nix flake receipt
///
/// When a signed flake receipt fails verification, mise leaves the receipt
/// unchanged and refuses to fall back automatically. Run this command with
/// the selection from the error (`shell:/nix/store/...drv`,
/// `output:/nix/store/...`, or `/nix/store/...`) so the next run can
/// substitute and record a fresh receipt.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct ForgetReceipt {
    /// The receipt selection (`shell:<drv>`, `output:<path>`, or `/nix/store/...`)
    #[usage(value_name = "SELECTION")]
    selection: String,

    /// Inherited from the root -n / --dry-run flag.
    #[usage(skip)]
    dry_run: bool,
}

impl ForgetReceipt {
    fn run(self) -> Result<()> {
        jdx_err::ensure!(
            !self.dry_run,
            "--dry-run is not supported for `mise nix store forget-receipt`"
        );
        #[cfg(nix_store)]
        return crate::file::run_blocking(move || {
            if crate::backend::nix_flake::forget_receipt(&self.selection)? {
                info!("forgot Nix receipt for {}", self.selection);
            } else {
                info!("no Nix receipt found for {}", self.selection);
            }
            Ok(())
        });
        #[cfg(not(nix_store))]
        jdx_err::bail!(
            "cannot forget receipt {}: the Nix store requires mise's Nix backend (Linux or macOS, built with the `nix` feature)",
            self.selection
        );
    }
}
