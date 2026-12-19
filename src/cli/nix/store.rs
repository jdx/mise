use eyre::Result;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod system;

/// [experimental] Check and repair objects in mise's Nix store, or set up /nix/store
#[derive(Debug, usage_rs::Args)]
pub(super) struct Store {
    #[usage(subcommand)]
    command: Command,
}

#[derive(Debug, usage_rs::Subcommands)]
enum Command {
    Repair(Repair),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Setup(system::Setup),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Status(system::Status),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Teardown(system::Teardown),
}

impl Store {
    pub(super) fn run(self) -> Result<()> {
        match self.command {
            Command::Repair(cmd) => cmd.run(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Command::Setup(cmd) => cmd.run(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Command::Status(cmd) => cmd.run(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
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
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return crate::file::run_blocking(move || {
            crate::backend::NixRoot::repair_store_object(&self.path)
        });
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        eyre::bail!(
            "cannot repair {}: the Nix store requires Linux or macOS",
            self.path
        );
    }
}
