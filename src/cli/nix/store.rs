use eyre::Result;

#[cfg(nix_store)]
mod system;

/// A build without the `nix` feature keeps these commands, so the docs and
/// `--help` stay the same and a user who switched binaries learns how to
/// finish a setup or teardown instead of seeing an unknown command.
#[cfg(all(nix_platform, not(nix_store)))]
mod system {
    use eyre::{Result, bail};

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
        dry_run: bool,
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
        dry_run: bool,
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

/// [experimental] Check and repair objects in mise's Nix store, or set up /nix/store
#[derive(Debug, usage_rs::Args)]
pub(super) struct Store {
    #[usage(subcommand)]
    command: Command,
}

#[derive(Debug, usage_rs::Subcommands)]
enum Command {
    Repair(Repair),
    #[cfg(nix_platform)]
    Setup(system::Setup),
    #[cfg(nix_platform)]
    Status(system::Status),
    #[cfg(nix_platform)]
    Teardown(system::Teardown),
}

impl Store {
    pub(super) fn run(self) -> Result<()> {
        match self.command {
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
