use eyre::Result;

#[cfg(nix_store)]
mod system;

/// [experimental] Clean up and repair mise's Nix store, or set up /nix/store
#[derive(Debug, usage_rs::Args)]
pub(super) struct Store {
    #[usage(subcommand)]
    command: Command,
}

#[derive(Debug, usage_rs::Subcommands)]
enum Command {
    Gc(Gc),
    Repair(Repair),
    #[cfg(nix_store)]
    Setup(system::Setup),
    #[cfg(nix_store)]
    Status(system::Status),
    #[cfg(nix_store)]
    Teardown(system::Teardown),
}

impl Store {
    pub(super) fn is_dry_run(&self) -> bool {
        matches!(&self.command, Command::Gc(gc) if gc.dry_run)
    }

    pub(super) fn inherit_dry_run(&mut self, dry_run: bool) {
        if let Command::Gc(gc) = &mut self.command {
            gc.dry_run |= dry_run;
        }
    }

    pub(super) fn is_gc(&self) -> bool {
        matches!(self.command, Command::Gc(_))
    }

    pub(super) fn run(self) -> Result<()> {
        match self.command {
            Command::Gc(cmd) => cmd.run(),
            Command::Repair(cmd) => cmd.run(),
            #[cfg(nix_store)]
            Command::Setup(cmd) => cmd.run(),
            #[cfg(nix_store)]
            Command::Status(cmd) => cmd.run(),
            #[cfg(nix_store)]
            Command::Teardown(cmd) => cmd.run(),
        }
    }
}

/// [experimental] Reclaim unreferenced signed objects in mise-managed Nix stores
///
/// Only dedicated stores mise created. Requires a reliable clock and
/// exclusive use by registry-aware clients. Does not remove installed tools
/// or flake data. A first observation starts seven days of grace. Each run
/// removes up to 32 objects per store. Use --dry-run to count unowned
/// objects before grace and batch limits, without advancing the timer.
///
/// After Nix installs and tool removals, mise also checks eligible stores
/// it created, removing up to eight objects per store per day. Set
/// MISE_NIX_AUTO_GC=0 to disable automatic cleanup.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise nix store gc --dry-run", help = "Count what could be reclaimed")
)]
struct Gc {
    /// Count unowned objects without removing anything or advancing the timer
    #[usage(short = 'n', long)]
    dry_run: bool,
}

impl Gc {
    fn run(self) -> Result<()> {
        #[cfg(nix_store)]
        return crate::file::run_blocking(move || {
            crate::backend::NixRoot::prune_store(self.dry_run)
        });
        #[cfg(not(nix_store))]
        eyre::bail!(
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
/// its files. Reinstall those with `mise install --force`. The list is kept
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
}

impl Repair {
    fn run(self) -> Result<()> {
        #[cfg(nix_store)]
        return crate::file::run_blocking(move || {
            crate::backend::NixRoot::repair_store_object(&self.path)
        });
        #[cfg(not(nix_store))]
        eyre::bail!(
            "cannot repair {}: the Nix store requires mise's Nix backend (Linux or macOS, built with the `nix` feature)",
            self.path
        );
    }
}
