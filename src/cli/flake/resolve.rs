use eyre::Result;

/// [experimental] Resolve a package, app or development shell to its Nix store paths
///
/// Evaluates the local flake and its locked inputs for this host. Prints
/// logical output paths without building them or running shell hooks.
/// Requires a trusted project on Linux or macOS. Verified public GitHub
/// inputs and pinned nixpkgs release archives are cached outside the
/// project for subsequent offline use.
/// Neither flake.lock nor mise.lock is written.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise flake resolve .#demo --app", help = "Inspect an app"),
    example("mise flake resolve", help = "Resolve the default package"),
    example(
        "mise flake resolve .#ci --dev-shell --json",
        help = "Inspect a named development shell"
    )
)]
pub(super) struct Resolve {
    /// Local directory with an optional #name (defaults to the nearest flake)
    #[usage(value_name = "FLAKE")]
    reference: Option<String>,

    /// Select a development shell using the nix develop search order
    #[usage(long)]
    dev_shell: bool,

    /// Show the logical program path for a flake app without running it
    #[usage(long, conflicts = ["dev_shell"])]
    app: bool,

    /// Include the selected attribute, system, derivation and all outputs in JSON
    #[usage(long)]
    json: bool,
}

impl Resolve {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn run(self) -> Result<()> {
        use crate::backend::nix_flake::{Target, resolve};
        let config = crate::config::Config::get().await?;
        let target = if self.app {
            Target::App
        } else if self.dev_shell {
            Target::DevShell
        } else {
            Target::Package
        };
        let result = resolve(config, self.reference.unwrap_or_default(), target).await?;
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&result)?);
        } else if let Some(program) = result.program {
            miseprintln!("{program}");
        } else {
            for path in result.outputs.values() {
                miseprintln!("{path}");
            }
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) async fn run(self) -> Result<()> {
        eyre::bail!("local Nix flake resolution requires Linux or macOS")
    }
}
