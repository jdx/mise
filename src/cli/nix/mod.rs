mod store;

use eyre::Result;

/// [experimental] Manage the Nix store mise keeps for Nix tools
#[derive(Debug, usage_rs::Args)]
pub(crate) struct Nix {
    #[usage(subcommand)]
    command: Command,
}

#[derive(Debug, usage_rs::Subcommands)]
enum Command {
    Store(store::Store),
}

impl Nix {
    pub(crate) async fn run(self) -> Result<()> {
        match self.command {
            Command::Store(cmd) => cmd.run(),
        }
    }
}
