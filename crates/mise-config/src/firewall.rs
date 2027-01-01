//! `[bootstrap.linux.firewall]`, `[bootstrap.macos.firewall]` and `[bootstrap.windows.firewall]`.
//! Each is applied only on its own platform, but every platform parses both the same way, so a shared config is checked
//! everywhere and the schema does not depend on the host.

use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FirewallBackend {
    #[default]
    Auto,
    Ufw,
    Firewalld,
    Nftables,
}

impl FirewallBackend {
    pub fn program(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Ufw => Some("ufw"),
            Self::Firewalld => Some("firewall-cmd"),
            Self::Nftables => Some("nft"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ufw => "ufw",
            Self::Firewalld => "firewalld",
            Self::Nftables => "nftables",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FirewallState {
    #[default]
    Enabled,
    Disabled,
    Absent,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FirewallPolicy {
    #[default]
    Allow,
    Deny,
    Reject,
}

impl FirewallPolicy {
    pub fn nft(self) -> &'static str {
        match self {
            Self::Allow => "accept",
            Self::Deny | Self::Reject => "drop",
        }
    }

    pub fn firewalld(self) -> &'static str {
        match self {
            Self::Allow => "ACCEPT",
            Self::Deny => "DROP",
            Self::Reject => "REJECT",
        }
    }

    pub fn ufw(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Reject => "reject",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FirewallRuleState {
    #[default]
    Present,
    Absent,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FirewallDirection {
    #[default]
    Incoming,
    Outgoing,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FirewallAction {
    #[default]
    Allow,
    Limit,
    Deny,
    Reject,
}

impl FirewallAction {
    pub fn ufw(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Limit => "limit",
            Self::Deny => "deny",
            Self::Reject => "reject",
        }
    }

    pub fn nft(self) -> &'static str {
        match self {
            Self::Allow => "accept",
            Self::Limit => unreachable!("nftables limit rules use a dedicated renderer"),
            Self::Deny => "drop",
            Self::Reject => "reject",
        }
    }

    pub fn firewalld(self) -> &'static str {
        match self {
            Self::Allow => "accept",
            Self::Limit => unreachable!("firewalld limit rules are rejected during validation"),
            Self::Deny => "drop",
            Self::Reject => "reject",
        }
    }

    pub fn preserves_access(self) -> bool {
        matches!(self, Self::Allow | Self::Limit)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum FirewallProtocol {
    Tcp,
    Udp,
    Sctp,
    Dccp,
}

impl FirewallProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
            Self::Sctp => "sctp",
            Self::Dccp => "dccp",
        }
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum FirewallPortToml {
    Single(#[schemars(range(min = 1))] u16),
    Range(#[schemars(regex(pattern = r"^[0-9]+[-:][0-9]+$"))] String),
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
pub struct FirewallRuleTomlConfig {
    /// stable managed rule identifier
    #[schemars(length(min = 1, max = 64), regex(pattern = r"^[A-Za-z0-9_-]+$"))]
    pub name: String,
    /// present adds the rule; absent removes a rule mise added earlier
    #[serde(default)]
    pub state: FirewallRuleState,
    /// traffic direction the rule matches
    #[serde(default)]
    pub direction: FirewallDirection,
    /// what to do with matching traffic; limit needs incoming TCP and is not available on firewalld
    #[serde(default)]
    pub action: FirewallAction,
    /// single port number or inclusive range
    pub port: Option<FirewallPortToml>,
    /// protocol to match; any when unset, and UFW supports only tcp and udp
    pub protocol: Option<FirewallProtocol>,
    /// source IPv4 or IPv6 CIDR network
    pub source: Option<String>,
    /// destination IPv4 or IPv6 CIDR network
    pub destination: Option<String>,
    /// network interface (nftables and UFW only)
    #[schemars(length(min = 1, max = 15), regex(pattern = r"^[A-Za-z0-9_.:-]+$"))]
    pub interface: Option<String>,
}

// The defaults below are what the firewall module uses when a key is absent.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
pub struct FirewallTomlConfig {
    /// firewall backend; auto reuses managed or active host infrastructure
    #[schemars(extend("default" = "auto"))]
    pub backend: Option<FirewallBackend>,
    /// desired lifecycle of mise-managed firewall state
    #[schemars(extend("default" = "enabled"))]
    pub state: Option<FirewallState>,
    /// default action for incoming traffic
    #[schemars(extend("default" = "deny"))]
    pub default_incoming: Option<FirewallPolicy>,
    /// default action for outgoing traffic
    #[schemars(extend("default" = "allow"))]
    pub default_outgoing: Option<FirewallPolicy>,
    /// treat the declared rules as the complete owned ruleset; UFW reset also removes unrelated UFW rules
    #[schemars(extend("default" = false))]
    pub exclusive: Option<bool>,
    /// allow default-deny or reject over SSH without a rule covering the connected peer
    #[schemars(extend("default" = false))]
    pub allow_lockout: Option<bool>,
    /// named firewall rules reconciled without deleting undeclared managed rules
    #[serde(default)]
    pub rules: Vec<FirewallRuleTomlConfig>,
}

// `[bootstrap.macos.firewall]` drives the macOS Application Firewall, which filters by
// application, not by port or address, so it has its own table instead of reusing the rules
// above. Unset keys leave the host's current value alone.

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MacosFirewallState {
    #[default]
    Enabled,
    Disabled,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MacosFirewallApp {
    /// allow incoming connections to the application
    Allow,
    /// block incoming connections to the application
    Block,
    /// remove the application from the firewall's list
    Absent,
}

#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
pub struct MacosFirewallTomlConfig {
    /// turn the Application Firewall on or off
    #[schemars(extend("default" = "enabled"))]
    pub state: Option<MacosFirewallState>,
    /// block all incoming connections except basic internet services such as DHCP and Bonjour; this also blocks sharing services such as Remote Login (SSH); unset leaves it as it is
    pub block_all: Option<bool>,
    /// stealth mode: do not answer ping or connection attempts to closed ports; unset leaves it as it is
    pub stealth_mode: Option<bool>,
    /// automatically allow built-in signed software to receive incoming connections; unset leaves it as it is
    pub allow_signed: Option<bool>,
    /// automatically allow downloaded signed software to receive incoming connections; unset leaves it as it is
    pub allow_signed_downloaded: Option<bool>,
    /// apply settings that block incoming SSH over an SSH session
    #[schemars(extend("default" = false))]
    pub allow_lockout: Option<bool>,
    /// applications keyed by absolute path (~/ is the user's home): allow, block, or absent to remove from the firewall's list; applications not listed are left alone
    #[serde(default)]
    #[schemars(extend("propertyNames" = {"pattern": "^(/|~/)"}))]
    pub apps: IndexMap<String, MacosFirewallApp>,
}

// `[bootstrap.windows.firewall]` holds rules for the Windows firewall. mise leaves the rest of it
// alone, so the other keys of the Linux table are parsed only to say that they do not apply.

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WindowsFirewallAction {
    /// let matching traffic through
    #[default]
    Allow,
    /// block matching traffic, also when another rule allows it
    Deny,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum WindowsFirewallProtocol {
    Tcp,
    Udp,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WindowsFirewallProfile {
    /// networks where the computer reaches its domain
    Domain,
    /// networks marked as private
    Private,
    /// all other networks
    Public,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
pub struct WindowsFirewallRuleTomlConfig {
    /// stable managed rule identifier
    #[schemars(length(min = 1, max = 64), regex(pattern = r"^[A-Za-z0-9_-]+$"))]
    pub name: String,
    /// present adds the rule; absent removes a rule mise added earlier
    #[serde(default)]
    pub state: FirewallRuleState,
    /// traffic direction the rule matches
    #[serde(default)]
    pub direction: FirewallDirection,
    /// what to do with matching traffic; deny wins over every allow rule
    #[serde(default)]
    pub action: WindowsFirewallAction,
    /// single port number or inclusive range at the destination of the traffic; needs protocol
    pub port: Option<FirewallPortToml>,
    /// protocol to match; any when unset
    pub protocol: Option<WindowsFirewallProtocol>,
    /// source IPv4 or IPv6 CIDR network
    pub source: Option<String>,
    /// destination IPv4 or IPv6 CIDR network
    pub destination: Option<String>,
    /// absolute path of the program that receives or sends the traffic; any when unset
    #[schemars(regex(pattern = r"^[A-Za-z]:[\\/]"))]
    pub program: Option<String>,
    /// network profiles that the rule is for; all when unset
    #[schemars(length(min = 1))]
    pub profiles: Option<Vec<WindowsFirewallProfile>>,
    #[schemars(skip)]
    pub interface: Option<toml::Value>,
}

#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
pub struct WindowsFirewallTomlConfig {
    /// apply rule changes that can cut off the SSH session that mise runs in
    #[schemars(extend("default" = false))]
    pub allow_lockout: Option<bool>,
    /// named firewall rules reconciled without deleting undeclared managed rules
    #[serde(default)]
    pub rules: Vec<WindowsFirewallRuleTomlConfig>,
    #[schemars(skip)]
    pub backend: Option<toml::Value>,
    #[schemars(skip)]
    pub state: Option<toml::Value>,
    #[schemars(skip)]
    pub default_incoming: Option<toml::Value>,
    #[schemars(skip)]
    pub default_outgoing: Option<toml::Value>,
    #[schemars(skip)]
    pub exclusive: Option<toml::Value>,
}

impl WindowsFirewallTomlConfig {
    /// `local` on top of this more global config: its keys, and its rules by name.
    pub fn merge(mut self, mut local: Self) -> Self {
        self.rules.retain(|rule| {
            !local
                .rules
                .iter()
                .any(|local| local.name.eq_ignore_ascii_case(&rule.name))
        });
        self.rules.append(&mut local.rules);
        Self {
            allow_lockout: local.allow_lockout.or(self.allow_lockout),
            rules: self.rules,
            backend: local.backend.or(self.backend),
            state: local.state.or(self.state),
            default_incoming: local.default_incoming.or(self.default_incoming),
            default_outgoing: local.default_outgoing.or(self.default_outgoing),
            exclusive: local.exclusive.or(self.exclusive),
        }
    }
}
