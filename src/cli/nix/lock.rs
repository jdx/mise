use jdx_err::Result;

/// [experimental] Create or complete a flake's flake.lock
///
/// Pins each input that flake.nix declares, as `nix flake lock` does, without
/// Nix. Inputs that are already locked and still match flake.nix keep their
/// revision. Use `mise nix update` to move them.
///
/// Only this command, `mise nix update` and `mise deps upgrade nix` write
/// flake.lock. Other flake commands leave the checkout untouched, and mise.lock
/// is separate. In a Git repository, add the new file with `git add flake.lock`:
/// a flake sees only files in the index.
///
/// Requires a trusted project, and a mise built with the `nix` feature on Linux
/// or macOS. An input needs an explicit URL such as
/// github:NixOS/nixpkgs/nixos-unstable: mise does not look up names in the
/// flake registry. It uses HTTPS without credentials and, unless a proxy is
/// configured, connects only to public hosts.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise nix lock", help = "Lock the nearest flake"),
    example(
        "mise nix lock --check",
        help = "Fail in CI if flake.lock does not match flake.nix"
    )
)]
pub(super) struct Lock {
    /// Local flake directory (defaults to the nearest flake)
    #[usage(value_name = "FLAKE")]
    flake: Option<String>,

    /// Write nothing, and fail if flake.lock is missing or lacks an input
    /// that flake.nix declares. Downloads nothing, so it also works offline.
    /// It does not look for newer revisions.
    #[usage(long, setting = "offline")]
    check: bool,

    /// Set by the root -n.
    #[usage(skip)]
    preview: bool,
}

impl Lock {
    pub(super) fn is_check(&self) -> bool {
        self.check
    }

    pub(super) fn inherit_dry_run(&mut self, dry_run: bool) {
        self.preview |= dry_run;
    }

    #[cfg(nix_store)]
    pub(super) async fn run(self) -> Result<()> {
        use crate::backend::nix_flake::{LockMode, LockRequest, lock};
        let config = crate::config::Config::get().await?;
        let request = LockRequest {
            reference: self.flake.unwrap_or_default(),
            update: None,
            mode: match (self.check, self.preview) {
                (true, _) => LockMode::Check,
                (false, true) => LockMode::Preview,
                (false, false) => LockMode::Write,
            },
        };
        lock(config, request).await
    }

    #[cfg(not(nix_store))]
    pub(super) async fn run(self) -> Result<()> {
        jdx_err::bail!(
            "locking a Nix flake requires mise's Nix backend (Linux or macOS, built with the `nix` feature)"
        )
    }
}
