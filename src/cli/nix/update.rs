use eyre::Result;

/// [experimental] Update the inputs in a flake's flake.lock
///
/// Locks each input to the newest revision of what flake.nix declares, as
/// `nix flake update` does, without Nix. Name inputs to update only those.
/// Creates flake.lock if it is missing.
///
/// Only this command and `mise nix lock` write flake.lock. mise.lock is
/// separate: update its tools with `mise upgrade`. Requires a trusted project
/// on Linux or macOS, and a network connection for remote inputs.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise nix update", help = "Update every input"),
    example("mise nix update nixpkgs", help = "Update one input"),
    example("mise -n nix update", help = "Show what would change")
)]
pub(super) struct Update {
    /// Inputs to update, or all without any. Name an input of an input as a/b.
    #[usage(value_name = "INPUTS")]
    inputs: Vec<String>,

    /// Local flake directory (defaults to the nearest flake)
    #[usage(long, value_name = "FLAKE")]
    flake: Option<String>,

    /// Lock INPUT to the flake reference REF instead of the one flake.nix
    /// declares. Name an input of an input as a/b. Can be repeated.
    #[usage(long, num_args = 2, value_names = ["INPUT", "REF"])]
    override_input: Vec<String>,

    /// Set by the root -n.
    #[usage(skip)]
    preview: bool,
}

impl Update {
    pub(super) fn inherit_dry_run(&mut self, dry_run: bool) {
        self.preview |= dry_run;
    }

    #[cfg(nix_store)]
    pub(super) async fn run(self) -> Result<()> {
        use crate::backend::nix_flake::{LockMode, LockRequest, lock};
        let config = crate::config::Config::get().await?;
        let request = LockRequest {
            reference: self.flake.unwrap_or_default(),
            update: Some(self.inputs),
            overrides: super::lock::overrides(self.override_input),
            mode: if self.preview {
                LockMode::Preview
            } else {
                LockMode::Write
            },
        };
        lock(config, request).await
    }

    #[cfg(not(nix_store))]
    pub(super) async fn run(self) -> Result<()> {
        eyre::bail!(
            "updating a Nix flake requires mise's Nix backend (Linux or macOS, built with the `nix` feature)"
        )
    }
}
