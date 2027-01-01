//! The Windows firewall, through its COM interface. Reading it needs no administrator rights.

use jdx_err::{Result, WrapErr, bail};
use windows::Win32::Foundation::{VARIANT_BOOL, VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::NetworkManagement::WindowsFirewall::*;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    IDispatch,
};
use windows::Win32::System::Ole::IEnumVARIANT;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BSTR, Interface};

pub(crate) const PROTOCOL_TCP: i32 = NET_FW_IP_PROTOCOL_TCP.0;
pub(crate) const PROTOCOL_UDP: i32 = NET_FW_IP_PROTOCOL_UDP.0;
pub(crate) const PROTOCOL_ANY: i32 = NET_FW_IP_PROTOCOL_ANY.0;
pub(crate) const ALL_PROFILES: i32 = NET_FW_PROFILE2_ALL.0;
/// The three profiles, each with the bit that stands for it.
pub(crate) const PROFILES: [(&str, i32); 3] = [
    ("domain", NET_FW_PROFILE2_DOMAIN.0),
    ("private", NET_FW_PROFILE2_PRIVATE.0),
    ("public", NET_FW_PROFILE2_PUBLIC.0),
];

/// One rule. Empty text stands for no limit, as `*` does.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Rule {
    pub(crate) name: String,
    pub(crate) group: String,
    pub(crate) enabled: bool,
    pub(crate) incoming: bool,
    pub(crate) allow: bool,
    pub(crate) protocol: i32,
    pub(crate) local_ports: String,
    pub(crate) remote_ports: String,
    pub(crate) local_addresses: String,
    pub(crate) remote_addresses: String,
    pub(crate) program: String,
    pub(crate) service: String,
    pub(crate) profiles: i32,
    /// Limited in a way that mise's rules never are: to some network interfaces, users, computers
    /// or apps, or to traffic that IPsec protects.
    pub(crate) other_limits: bool,
    /// Whether traffic that a router did not ask for gets in too.
    pub(crate) edge_traversal: bool,
}

/// A profile that applies to a network the computer is on now.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ActiveProfile {
    pub(crate) name: &'static str,
    pub(crate) bit: i32,
    pub(crate) enabled: bool,
    pub(crate) allows_incoming: bool,
    pub(crate) blocks_all_incoming: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Firewall {
    pub(crate) profiles: Vec<ActiveProfile>,
    /// Whether Group Policy decides, so that local rules can have no effect.
    pub(crate) group_policy: bool,
    pub(crate) rules: Vec<Rule>,
}

pub(crate) struct Policy {
    policy: INetFwPolicy2,
    rules: INetFwRules,
}

/// Call `use_it` with the firewall, on a thread of its own, since COM is set up per thread and
/// another user of this one can have set it up in another way.
pub(crate) fn with_policy<T: Send>(use_it: impl FnOnce(&Policy) -> Result<T> + Send) -> Result<T> {
    on_com_thread(|| {
        // SAFETY: COM is set up on this thread
        let policy: INetFwPolicy2 =
            unsafe { CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER) }
                .wrap_err("failed to open the Windows firewall")?;
        // SAFETY: a valid interface
        let rules = unsafe { policy.Rules() }.wrap_err("failed to read the firewall rules")?;
        use_it(&Policy { policy, rules })
    })
}

fn on_com_thread<T: Send>(run: impl FnOnce() -> Result<T> + Send) -> Result<T> {
    struct Com;
    impl Drop for Com {
        fn drop(&mut self) {
            // SAFETY: matches the successful CoInitializeEx of this thread
            unsafe { CoUninitialize() };
        }
    }
    std::thread::scope(|scope| {
        let thread = scope.spawn(|| {
            // SAFETY: the thread is new, and sets COM up once
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
                .ok()
                .wrap_err("failed to set up COM")?;
            let _com = Com;
            run()
        });
        match thread.join() {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}

pub(crate) fn inspect() -> Result<Firewall> {
    with_policy(Policy::read)
}

impl Policy {
    pub(crate) fn read(&self) -> Result<Firewall> {
        // SAFETY: a valid interface, here and below
        let current = unsafe { self.policy.CurrentProfileTypes() }
            .wrap_err("failed to read the active firewall profiles")?;
        let profiles = PROFILES
            .into_iter()
            .filter(|(_, bit)| current & bit != 0)
            .map(|(name, bit)| {
                let profile = NET_FW_PROFILE_TYPE2(bit);
                // SAFETY: as above
                unsafe {
                    Ok(ActiveProfile {
                        name,
                        bit,
                        enabled: self.policy.get_FirewallEnabled(profile)?.as_bool(),
                        allows_incoming: self.policy.get_DefaultInboundAction(profile)?
                            == NET_FW_ACTION_ALLOW,
                        blocks_all_incoming: self
                            .policy
                            .get_BlockAllInboundTraffic(profile)?
                            .as_bool(),
                    })
                }
            })
            .collect::<windows::core::Result<Vec<_>>>()
            .wrap_err("failed to read the active firewall profiles")?;
        // SAFETY: as above
        let group_policy = unsafe { self.policy.LocalPolicyModifyState() }
            .is_ok_and(|state| state == NET_FW_MODIFY_STATE_GP_OVERRIDE);
        Ok(Firewall {
            profiles,
            group_policy,
            rules: self.read_rules()?,
        })
    }

    fn read_rules(&self) -> Result<Vec<Rule>> {
        let failed = "failed to list the firewall rules";
        // SAFETY: valid interfaces, and an array that receives one element
        let list: IEnumVARIANT = unsafe { self.rules._NewEnum() }
            .and_then(|list| list.cast())
            .wrap_err(failed)?;
        let mut rules = vec![];
        loop {
            let mut item = [VARIANT::default()];
            let mut count = 0;
            // SAFETY: as above
            unsafe { list.Next(&mut item, &mut count) }
                .ok()
                .wrap_err(failed)?;
            if count == 0 {
                return Ok(rules);
            }
            let rule: INetFwRule = IDispatch::try_from(&item[0])
                .and_then(|rule| rule.cast())
                .wrap_err(failed)?;
            // SAFETY: a valid interface
            let name = unsafe { rule.Name() }.wrap_err(failed)?;
            rules.push(read_rule(&rule).wrap_err_with(|| format!("failed to read rule '{name}'"))?);
        }
    }

    pub(crate) fn add(&self, rule: &Rule) -> Result<()> {
        let new =
            new_rule(rule).wrap_err_with(|| format!("failed to make rule '{}'", rule.name))?;
        // SAFETY: valid interfaces
        unsafe { self.rules.Add(&new) }
            .wrap_err_with(|| format!("failed to add rule '{}'", rule.name))
    }

    /// Remove one rule with the name, which can be any of them.
    pub(crate) fn remove(&self, name: &str) -> Result<()> {
        // SAFETY: a valid interface
        unsafe { self.rules.Remove(&BSTR::from(name)) }
            .wrap_err_with(|| format!("failed to remove rule '{name}'"))
    }

    pub(crate) fn rename(&self, name: &str, new_name: &str) -> Result<()> {
        // SAFETY: valid interfaces
        unsafe {
            self.rules
                .Item(&BSTR::from(name))
                .and_then(|rule| rule.SetName(&BSTR::from(new_name)))
        }
        .wrap_err_with(|| format!("failed to rename rule '{name}' to '{new_name}'"))
    }
}

fn read_rule(rule: &INetFwRule) -> windows::core::Result<Rule> {
    // A rule without a value for one of these, such as the ports of a protocol that has none,
    // fails to give it.
    let text = |value: windows::core::Result<BSTR>| value.unwrap_or_default().to_string();
    // SAFETY: a valid interface
    unsafe {
        let limits: INetFwRule3 = rule.cast()?;
        let interface_types = text(rule.InterfaceTypes());
        Ok(Rule {
            name: rule.Name()?.to_string(),
            group: text(rule.Grouping()),
            enabled: rule.Enabled()?.as_bool(),
            incoming: rule.Direction()? == NET_FW_RULE_DIR_IN,
            allow: rule.Action()? == NET_FW_ACTION_ALLOW,
            protocol: rule.Protocol()?,
            local_ports: text(rule.LocalPorts()),
            remote_ports: text(rule.RemotePorts()),
            local_addresses: text(rule.LocalAddresses()),
            remote_addresses: text(rule.RemoteAddresses()),
            program: text(rule.ApplicationName()),
            service: text(rule.ServiceName()),
            profiles: rule.Profiles()?,
            other_limits: !rule.Interfaces()?.is_empty()
                || !(interface_types.is_empty() || interface_types.eq_ignore_ascii_case("all"))
                || limits.SecureFlags()? != NET_FW_AUTHENTICATE_NONE.0
                || [
                    limits.LocalAppPackageId(),
                    limits.LocalUserOwner(),
                    limits.LocalUserAuthorizedList(),
                    limits.RemoteUserAuthorizedList(),
                    limits.RemoteMachineAuthorizedList(),
                ]
                .into_iter()
                .any(|limit| !text(limit).is_empty()),
            edge_traversal: rule.EdgeTraversal()?.as_bool(),
        })
    }
}

/// A rule that is not in the firewall yet.
fn new_rule(rule: &Rule) -> Result<INetFwRule> {
    if rule.other_limits || !rule.service.is_empty() {
        bail!("such rules are not supported");
    }
    let flag = |value: bool| -> VARIANT_BOOL { if value { VARIANT_TRUE } else { VARIANT_FALSE } };
    // SAFETY: COM is set up on this thread, and the interface is valid
    unsafe {
        let new: INetFwRule = CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER)?;
        new.SetName(&BSTR::from(&rule.name))?;
        new.SetDescription(&BSTR::from("Managed by mise bootstrap"))?;
        new.SetGrouping(&BSTR::from(&rule.group))?;
        new.SetDirection(if rule.incoming {
            NET_FW_RULE_DIR_IN
        } else {
            NET_FW_RULE_DIR_OUT
        })?;
        new.SetAction(if rule.allow {
            NET_FW_ACTION_ALLOW
        } else {
            NET_FW_ACTION_BLOCK
        })?;
        // The ports need the protocol.
        new.SetProtocol(rule.protocol)?;
        for (value, set) in [
            (&rule.local_ports, INetFwRule::SetLocalPorts as Setter),
            (&rule.remote_ports, INetFwRule::SetRemotePorts),
            (&rule.local_addresses, INetFwRule::SetLocalAddresses),
            (&rule.remote_addresses, INetFwRule::SetRemoteAddresses),
            (&rule.program, INetFwRule::SetApplicationName),
        ] {
            if !value.is_empty() {
                set(&new, &BSTR::from(value))?;
            }
        }
        new.SetProfiles(rule.profiles)?;
        new.SetEdgeTraversal(flag(rule.edge_traversal))?;
        new.SetEnabled(flag(rule.enabled))?;
        Ok(new)
    }
}

type Setter = unsafe fn(&INetFwRule, &BSTR) -> windows::core::Result<()>;

/// What Windows makes of a rule that lets in only traffic that IPsec authenticates.
#[cfg(test)]
pub(crate) fn with_ipsec_as_windows_reads(rule: &Rule) -> Result<Rule> {
    on_com_thread(|| {
        let new = new_rule(rule)?;
        // SAFETY: a valid interface
        unsafe {
            new.cast::<INetFwRule3>()?
                .SetSecureFlags(NET_FW_AUTHENTICATE_WITH_INTEGRITY.0)?;
        }
        Ok(read_rule(&new)?)
    })
}

/// What Windows makes of a rule, without adding it to the firewall.
#[cfg(test)]
pub(crate) fn as_windows_reads(rule: &Rule) -> Result<Rule> {
    on_com_thread(|| Ok(read_rule(&new_rule(rule)?)?))
}
