//! Paired setup between two terminals.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use jdx_err::{Result, bail};

/// Receive and review a project from a computer running mise bootstrap offer
///
/// On Linux and macOS. Both screens must be visible to the operator. The
/// first approval lets mise load the project, which can already run code.
/// The second applies the preview. One-time access is the default.
/// Use --pull to review and install automatic updates as root.
#[derive(Debug, usage_rs::Args)]
pub(super) struct Setup {
    /// Fetch this GitHub repository, skipping the source questions
    #[usage(long, value_name = "OWNER/REPO", conflicts = "local")]
    repo: Option<String>,
    /// Fetch a branch or tag
    ///
    /// One-time setup follows the repository default branch. Recurring pulls
    /// default to main and treat short names as branches. For a tag with
    /// --pull, use the full ref, such as refs/tags/live.
    #[usage(long, requires = "repo", value_name = "REF")]
    branch: Option<String>,
    /// Receive a local snapshot, skipping the source questions
    #[usage(long)]
    local: bool,
    /// Print both computers' commands as JSON without pairing. Use with --repo or --local.
    #[usage(long)]
    plan: bool,
    /// Enroll in recurring GitHub updates using a root-owned mise executable
    #[usage(long, conflicts = "local", requires = "repo")]
    pull: bool,
    /// Check for updates this often (default 30m, minimum 1m)
    #[usage(long, requires = "pull", value_name = "DURATION")]
    interval: Option<String>,
    /// Account to act for during updates (defaults to the current user)
    #[usage(long, requires = "pull", value_name = "NAME")]
    user: Option<String>,
    /// Let everyone who can update the ref run code as root
    #[usage(long, requires = "pull")]
    skip_signature_verification: bool,
    /// Use iroh's public relays to connect across networks with a pasted invitation
    #[usage(long, conflicts = "direct")]
    internet: bool,
    /// Use a pasted ID@HOST:PORT with no discovery or relay
    #[usage(long)]
    direct: bool,
    /// Use this iroh relay instead of the public relays (implies --internet)
    #[usage(long, conflicts = "direct", value_name = "HTTPS_URL")]
    relay: Option<String>,
    /// Use a short invitation and try direct via Cloudflare STUN before relaying
    #[usage(long, conflicts = "direct", value_name = "WSS_URL")]
    rendezvous: Option<String>,
    /// Advertise a generic name on the local network
    #[usage(long)]
    anonymous: bool,
    /// Stop after previewing changes
    #[usage(long)]
    pub(super) dry_run: bool,
}

/// Help a computer running mise bootstrap setup fetch a project or enroll for updates
///
/// On Linux and macOS. Approve a single read-only GitHub repository or
/// select a local directory to send. The GitHub credential stays here.
#[derive(Debug, usage_rs::Args)]
pub(super) struct Offer {
    /// Use iroh's public relays to connect across networks with a pasted invitation
    #[usage(long, conflicts = "direct")]
    internet: bool,
    /// Use a pasted ID@HOST:PORT with no discovery or relay
    #[usage(long)]
    direct: bool,
    /// Use this iroh relay instead of the public relays (implies --internet)
    #[usage(long, conflicts = "direct", value_name = "HTTPS_URL")]
    relay: Option<String>,
    /// Use a short invitation and try direct via Cloudflare STUN before relaying
    #[usage(long, conflicts = "direct", value_name = "WSS_URL")]
    rendezvous: Option<String>,
    /// SSH signing public key (.pub) to offer for signed pulls (defaults to the global Git user.signingKey)
    #[usage(long, value_name = "FILE")]
    signer: Option<std::path::PathBuf>,
    /// Exclude an additional glob from a local project snapshot
    #[usage(long, value_name = "GLOB")]
    exclude: Vec<String>,
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl Setup {
    pub(super) async fn run(self) -> Result<()> {
        bail!("setup requires Linux or macOS")
    }
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl Offer {
    pub(super) async fn run(self) -> Result<()> {
        bail!("offer requires Linux or macOS")
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "pairing/session.rs"]
mod session;
