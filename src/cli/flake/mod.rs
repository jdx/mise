mod resolve;

use eyre::Result;
use resolve::Resolve;

/// [experimental] Inspect a local Nix flake without installing Nix
#[derive(Debug, usage_rs::Args)]
pub(crate) struct Flake {
    #[usage(subcommand)]
    command: Command,
}

#[derive(Debug, usage_rs::Subcommands)]
enum Command {
    Resolve(Resolve),
}

impl Flake {
    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            Command::Resolve(args) => args.run().await,
        }
    }
}
