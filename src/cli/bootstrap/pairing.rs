//! One-shot setup between two terminals.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use jdx_err::{Result, bail};

/// Receive and review a project from a computer running mise bootstrap offer
///
/// On Linux and macOS. Both screens must be visible to the operator. The
/// first approval lets mise load the project, which can already run code.
/// The second applies the preview. Nothing is enrolled for future pulls.
#[derive(Debug, usage_rs::Args)]
pub(super) struct Setup {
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

/// Help a computer running mise bootstrap setup fetch its project once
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
