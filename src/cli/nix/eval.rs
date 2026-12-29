use jdx_err::Result;

/// [experimental] Resolve a package, app or development shell to its Nix store paths
///
/// Evaluates the local flake and its locked inputs for this host. Prints
/// logical output paths without building the selected package or running shell hooks.
/// Requires a trusted project on Linux or macOS. Verified public GitHub
/// inputs and pinned nixpkgs release archives are cached outside the
/// project for subsequent offline use.
/// The result is cached too, and is reused until something it depends on
/// changes. Evaluations that import generated files or fetch other sources
/// always run again.
/// Neither flake.lock nor mise.lock is written.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise nix eval '.#demo' --app", help = "Inspect an app"),
    example("mise nix eval", help = "Resolve the default package"),
    example(
        "mise nix eval '.#ci' --dev-shell --json",
        help = "Inspect a named development shell"
    )
)]
pub(super) struct Eval {
    #[usage(flatten)]
    source: super::Source,

    /// Select a development shell using the nix develop search order
    #[usage(long)]
    dev_shell: bool,

    /// Show the logical program path for a flake app without running it
    #[usage(long, conflicts = ["dev_shell"])]
    app: bool,

    /// Allow one pinned shallow Git tree for this whole root. Repeat up to
    /// 32 times with root=SRI,url=HTTPS,rev=SHA1,lastModified=SECONDS,narHash=SRI
    /// from an independently verified source. Any code in the evaluation
    /// can read each approved tree. Repeat approvals for offline use.
    #[usage(long, value_name = "PIN")]
    allow_shallow_git: Vec<String>,

    /// Include the selected attribute, system, derivation and all outputs in JSON
    #[usage(long)]
    json: bool,
}

impl Eval {
    #[cfg(nix_store)]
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
        let result = resolve(
            config,
            self.source.request(false)?,
            target,
            self.allow_shallow_git,
        )
        .await?;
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

    #[cfg(not(nix_store))]
    pub(super) async fn run(self) -> Result<()> {
        jdx_err::bail!(
            "local Nix flake resolution requires mise's Nix backend (Linux or macOS, built with the `nix` feature)"
        )
    }
}
