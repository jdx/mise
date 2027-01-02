//! Discovery supplies a route only. Compare a name bound to the TLS exporter on
//! both terminals before revealing the repository, including when the peer came
//! from mDNS.
use super::{ask, confirm, relay, wizard::Cancel};
use crate::ui::theme::get_theme;
use demand::{DemandOption, Select};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl,
    endpoint::{Connection, QuicTransportConfig, RecvStream, SendStream, presets},
};
use jdx_err::{Result, WrapErr, bail, err};
use mdns_sd::{ScopedIp, ServiceDaemon, ServiceEvent, ServiceInfo};
use sha2::{Digest, Sha256};
use std::{
    net::{SocketAddr, SocketAddrV6},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};

const SERVICE: &str = "_mise-setup._udp.local.";
const ALPN: &[u8] = b"mise/bootstrap/2";
pub(super) type Stream = tokio::io::Join<RecvStream, SendStream>;

pub(super) fn name([a, b, c, d, e]: [u8; 5]) -> String {
    const ADJ: [&str; 64] = [
        "amber", "autumn", "bright", "brisk", "blue", "bold", "brave", "busy", "calm", "clear",
        "cool", "coral", "crisp", "dark", "deep", "dusty", "early", "empty", "fair", "fast",
        "fine", "frosty", "gentle", "gold", "green", "happy", "hidden", "icy", "ivory", "jade",
        "jolly", "kind", "late", "lazy", "light", "little", "lucky", "merry", "mild", "misty",
        "neat", "old", "open", "pale", "pink", "plain", "proud", "purple", "quiet", "rapid", "red",
        "round", "royal", "shy", "silver", "small", "snowy", "soft", "still", "sunny", "swift",
        "tall", "warm", "wild",
    ];
    const NOUN: [&str; 64] = [
        "apple", "arch", "bay", "beach", "bear", "bird", "brook", "canyon", "cave", "cliff",
        "cloud", "coast", "comet", "crane", "creek", "dawn", "deer", "delta", "dove", "dream",
        "dune", "eagle", "field", "finch", "flower", "forest", "fox", "frog", "glade", "grove",
        "harbor", "hawk", "hill", "island", "kite", "lake", "leaf", "lion", "maple", "meadow",
        "moon", "oak", "ocean", "otter", "owl", "panda", "peak", "pine", "pond", "rain", "raven",
        "reef", "ridge", "river", "rock", "sky", "star", "stone", "storm", "sun", "tide", "tree",
        "wave", "wind",
    ];
    let n = u32::from_be_bytes([0, c, d, e]) % 1_000_000;
    format!(
        "{}-{}-{n:06}",
        ADJ[usize::from(a % 64)],
        NOUN[usize::from(b % 64)]
    )
}

fn hash(label: &[u8], parts: [&[u8; 32]; 3]) -> [u8; 32] {
    let mut hash = Sha256::new_with_prefix(label);
    for part in parts {
        hash.update(part);
    }
    hash.finalize().into()
}

/// The name that both screens show for the connection with this exporter.
///
/// The name is short, so a machine in the middle could try handshakes until its
/// two connections give the same one. Each side therefore adds a nonce, and offer
/// commits to its own before it sees setup's. Whoever is in the middle has to fix
/// its nonce on each connection before it can know the name, which leaves one
/// guess for each pairing. Never reveal offer's nonce before setup's arrives.
async fn comparison(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    setup: bool,
    exporter: &[u8; 32],
) -> Result<String> {
    const COMMIT: &[u8] = b"mise-bootstrap-v2 commitment";
    const NAME: &[u8] = b"mise-bootstrap-v2 comparison";
    let own: [u8; 32] = rand::random();
    let commitment = |nonce| hash(COMMIT, [exporter, nonce, &[0; 32]]);
    let mut peer = [0; 32];
    let (offer_nonce, setup_nonce) = if setup {
        let mut committed = [0; 32];
        stream.read_exact(&mut committed).await?;
        stream.write_all(&own).await?;
        stream.flush().await?;
        stream.read_exact(&mut peer).await?;
        if commitment(&peer) != committed {
            bail!("could not verify connection: the other computer changed its commitment");
        }
        (peer, own)
    } else {
        stream.write_all(&commitment(&own)).await?;
        stream.flush().await?;
        stream.read_exact(&mut peer).await?;
        stream.write_all(&own).await?;
        stream.flush().await?;
        (own, peer)
    };
    let [a, b, c, d, e, ..] = hash(NAME, [exporter, &offer_nonce, &setup_nonce]);
    Ok(name([a, b, c, d, e]))
}

pub(super) struct Network<'a> {
    pub(super) deadline: std::time::Instant,
    direct: bool,
    mode: RelayMode,
    server: Option<&'a str>,
    active: std::sync::OnceLock<Endpoint>,
}

impl<'a> Network<'a> {
    pub(super) fn new(
        internet: bool,
        direct: bool,
        custom: Option<&str>,
        server: Option<&'a str>,
    ) -> Result<Self> {
        let mode = if let Some(url) = custom {
            let parsed = url::Url::parse(url)?;
            if parsed.scheme() != "https"
                || parsed.host().is_none()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
                || parsed.query().is_some()
                || parsed.fragment().is_some()
                || parsed.path() != "/"
            {
                bail!("use an https:// relay origin without credentials");
            }
            RelayMode::custom([url.parse::<RelayUrl>()?])
        } else if internet || server.is_some() {
            RelayMode::Default
        } else {
            RelayMode::Disabled
        };
        if direct && !matches!(mode, RelayMode::Disabled) {
            bail!("--direct cannot use a relay");
        }
        Ok(Self {
            deadline: std::time::Instant::now() + super::WINDOW,
            direct,
            mode,
            server,
            active: std::sync::OnceLock::new(),
        })
    }

    // Keep the endpoint alive outside the timed exchange. Explicit close
    // also wakes the peer on cancellation or a rejected comparison.
    pub(super) fn track(&self, endpoint: Endpoint) {
        let _ = self.active.set(endpoint);
    }

    pub(super) async fn close(&self) {
        if let Some(active) = self.active.get() {
            active.close().await;
        }
    }

    pub(super) fn internet(&self) -> bool {
        !matches!(self.mode, RelayMode::Disabled)
    }
}

pub(super) async fn endpoint(
    mode: RelayMode,
    bind: Option<SocketAddr>,
    key: iroh::SecretKey,
) -> Result<Endpoint> {
    let mut builder = Endpoint::builder(presets::Minimal).secret_key(key);
    if let Some(bind) = bind {
        builder = builder.bind_addr(bind)?;
    }
    let endpoint = builder
        .alpns(vec![ALPN.to_vec()])
        .relay_mode(mode)
        .transport_config(
            QuicTransportConfig::builder()
                .keep_alive_interval(Duration::from_secs(5))
                .build(),
        )
        .bind()
        .await?;
    Ok(endpoint)
}

async fn manual(endpoint: &Endpoint, network: &Network<'_>, setup: bool) -> Result<Connection> {
    if network.internet() {
        timeout(Duration::from_secs(30), endpoint.online())
            .await
            .wrap_err("iroh relay unavailable")?;
    }
    if setup {
        if network.direct {
            safe_eprintln!("Run mise bootstrap offer --direct on the other computer.");
        } else if matches!(network.mode, RelayMode::Default) {
            safe_eprintln!("Run mise bootstrap offer --internet on the other computer.");
        }
        let addr = endpoint.addr();
        if network.direct {
            if addr.ip_addrs().next().is_none() {
                bail!("no local address available");
            }
            for ip in addr.ip_addrs() {
                safe_eprintln!("Invitation for offer    {}@{ip}", endpoint.id());
            }
        } else {
            let home = addr
                .relay_urls()
                .next()
                .ok_or_else(|| err!("no home relay"))?;
            safe_eprintln!("Invitation for offer    {}@{home}", endpoint.id());
        }
        return accept(endpoint).await;
    }
    let input = ask("Invitation from setup", network.deadline).await?;
    let (id, target) = input
        .split_once('@')
        .ok_or_else(|| err!("expected ID@address"))?;
    let mut peer = EndpointAddr::new(id.parse()?);
    if network.direct {
        let mut addresses = tokio::net::lookup_host(target).await?.take(16).peekable();
        if addresses.peek().is_none() {
            bail!("no address for host");
        }
        for address in addresses {
            peer = peer.with_ip_addr(address);
        }
    } else {
        peer = relay::with_relay(peer, target, &network.mode)?;
    }
    Ok(endpoint.connect(peer, ALPN).await?)
}

pub(super) async fn connect(
    endpoint: &Endpoint,
    setup: bool,
    peer: EndpointAddr,
) -> Result<Connection> {
    if setup {
        let connection = accept(endpoint).await?;
        if connection.remote_id() != peer.id {
            bail!("unexpected peer");
        }
        Ok(connection)
    } else {
        Ok(endpoint.connect(peer, ALPN).await?)
    }
}

pub(super) async fn pair(
    network: &Network<'_>,
    setup: bool,
    anonymous: bool,
) -> Result<(Connection, Stream)> {
    let conn = if let Some(server) = network.server {
        let invitation = if setup {
            name(rand::random())
        } else {
            ask("Invitation from setup", network.deadline).await?
        };
        relay::exchange(server, &invitation, setup, &network.mode, network).await?
    } else {
        let endpoint = endpoint(network.mode.clone(), None, iroh::SecretKey::generate()).await?;
        network.track(endpoint.clone());
        if network.direct || network.internet() {
            manual(&endpoint, network, setup).await?
        } else if setup {
            listen(&endpoint, anonymous).await?
        } else {
            discover(&endpoint, network.deadline).await?
        }
    };
    let mut exporter = [0; 32];
    conn.export_keying_material(&mut exporter, b"EXPORTER-mise-bootstrap-v2", b"")
        .map_err(|_| err!("could not verify connection"))?;
    let (mut stream, comparison) = timeout(Duration::from_secs(15), async {
        // Offer writes first, which is what makes the stream appear at setup.
        let (send, recv) = if setup {
            conn.accept_bi().await?
        } else {
            conn.open_bi().await?
        };
        let mut stream = tokio::io::join(recv, send);
        let comparison = comparison(&mut stream, setup, &exporter).await?;
        Ok::<_, jdx_err::Report>((stream, comparison))
    })
    .await
    .wrap_err("the other computer did not finish verifying the connection")??;
    if network.internet() && (network.server.is_none() || !direct(&conn)) {
        let _ = timeout(Duration::from_secs(4), async {
            while !direct(&conn) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        safe_eprintln!(
            "Current path    {} (may switch between direct and iroh relay)",
            if direct(&conn) { "Direct" } else { "Relayed" }
        );
    }
    safe_eprintln!("Compare on both screens    {}", comparison);
    tokio::select! {
        _ = conn.closed() => bail!("other computer disconnected"),
        answer = confirm("Do both screens show exactly the same comparison name?", network.deadline) => answer?,
    }
    stream.write_u8(1).await?;
    if stream.read_u8().await? != 1 {
        bail!("pairing declined");
    }
    Ok((conn, stream))
}

fn direct(conn: &Connection) -> bool {
    conn.paths().iter().any(|p| p.is_selected() && p.is_ip())
}

async fn accept(endpoint: &Endpoint) -> Result<Connection> {
    let incoming = endpoint
        .accept()
        .await
        .ok_or_else(|| err!("setup closed"))?;
    Ok(timeout(Duration::from_secs(15), incoming).await??)
}

struct Discovery(ServiceDaemon);
impl Drop for Discovery {
    fn drop(&mut self) {
        let _ = self.0.shutdown();
    }
}

fn label(s: &str) -> String {
    let clean: String = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c))
        .take(48)
        .collect();
    if clean.is_empty() {
        "Computer".into()
    } else {
        clean
    }
}

async fn listen(endpoint: &Endpoint, anonymous: bool) -> Result<Connection> {
    let sockets = endpoint.bound_sockets();
    let port = |v4| {
        sockets
            .iter()
            .find(|a| a.is_ipv4() == v4)
            .map(SocketAddr::port)
            .unwrap_or_default()
    };
    let host = if anonymous {
        "Computer".into()
    } else {
        label(&nix::unistd::gethostname()?.to_string_lossy())
    };
    let id = format!("mise-{:016x}", rand::random::<u64>());
    let mdns = Discovery(ServiceDaemon::new()?);
    let info = ServiceInfo::new(
        SERVICE,
        &id,
        &format!("{id}.local."),
        "",
        port(true).max(1),
        &[
            ("name", host.as_str()),
            ("v", "1"),
            ("id", &endpoint.id().to_string()),
            ("v6", &port(false).to_string()),
        ][..],
    )?
    .enable_addr_auto();
    mdns.0.register(info)?;
    safe_eprintln!("Waiting as {host}. Run mise bootstrap offer on the other computer.");
    accept(endpoint).await
}

type Choice = (String, EndpointId);
struct Picker {
    choices: demand::OptionsHandle<Choice>,
    _cancel: Cancel,
    worker: tokio::task::JoinHandle<std::io::Result<Choice>>,
}

struct Peer {
    option: DemandOption<Choice>,
    addresses: Vec<SocketAddr>,
}

fn options(peers: &std::collections::BTreeMap<String, Peer>) -> Vec<DemandOption<Choice>> {
    peers.values().map(|peer| peer.option.clone()).collect()
}

async fn discover(endpoint: &Endpoint, deadline: std::time::Instant) -> Result<Connection> {
    let mdns = Discovery(ServiceDaemon::new()?);
    let events = mdns.0.browse(SERVICE)?;
    safe_eprintln!("Looking for computers running mise bootstrap setup…");
    let mut peers = std::collections::BTreeMap::<String, Peer>::new();
    let mut until = None;
    let mut picker: Option<Picker> = None;
    let selected = loop {
        // Keep the single-peer shortcut. Once the picker is on screen
        // always wait for a choice, even if only one computer remains.
        let event = if let Some(picker) = &mut picker {
            tokio::select! {
                choice = &mut picker.worker => break choice??,
                event = events.recv_async() => event?,
            }
        } else if let Some(end) = until {
            match tokio::time::timeout_at(end, events.recv_async()).await {
                Ok(event) => event?,
                Err(_) if peers.len() == 1 => {
                    break peers.values().next().unwrap().option.item.clone();
                }
                Err(_) => {
                    let mut select = Select::new("Which computer are you setting up?")
                        .description("Discovering computers on the local network")
                        .deadline(deadline);
                    let choices = select.options_handle();
                    choices.set_options(options(&peers));
                    let cancel = Cancel(select.handle());
                    let worker =
                        tokio::task::spawn_blocking(move || select.theme(&get_theme()).run());
                    picker = Some(Picker {
                        choices,
                        _cancel: cancel,
                        worker,
                    });
                    continue;
                }
            }
        } else {
            events.recv_async().await?
        };
        match event {
            ServiceEvent::ServiceResolved(info)
                if info.get_property_val_str("v") == Some("1") && peers.len() < 32 =>
            {
                let name = label(info.get_property_val_str("name").unwrap_or_default());
                let Some(id) = info
                    .get_property_val_str("id")
                    .and_then(|s| s.parse::<EndpointId>().ok())
                else {
                    continue;
                };
                let v6 = info
                    .get_property_val_str("v6")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_default();
                let mut addresses = vec![];
                for ip in info.get_addresses().iter().take(16) {
                    let addr = match ip {
                        ScopedIp::V6(v) if v.addr().is_unicast_link_local() => {
                            SocketAddr::V6(SocketAddrV6::new(*v.addr(), v6, 0, v.scope_id().index))
                        }
                        _ => SocketAddr::new(
                            ip.to_ip_addr(),
                            if ip.to_ip_addr().is_ipv4() {
                                info.get_port()
                            } else {
                                v6
                            },
                        ),
                    };
                    if addr.port() > 0 && !addr.ip().is_unspecified() && !addr.ip().is_multicast() {
                        addresses.push(addr);
                    }
                }
                addresses.sort();
                if !addresses.is_empty() {
                    let service = info.get_fullname().to_owned();
                    let option = peers
                        .get(&service)
                        .filter(|p| p.option.item.1 == id)
                        .map(|p| p.option.clone())
                        .unwrap_or_else(|| DemandOption::with_label(&name, (service.clone(), id)))
                        .label(&name)
                        .description(&addresses[0].to_string());
                    peers.insert(service, Peer { option, addresses });
                    until.get_or_insert(tokio::time::Instant::now() + Duration::from_millis(1200));
                }
            }
            ServiceEvent::ServiceRemoved(_, id) => {
                peers.remove(&id);
                if peers.is_empty() {
                    until = None;
                }
            }
            _ => continue,
        }
        if let Some(picker) = &picker {
            picker.choices.set_options(options(&peers));
        }
    };
    let Peer { option, addresses } = peers
        .remove(&selected.0)
        .filter(|p| p.option.item == selected)
        .ok_or_else(|| err!("that computer is no longer available"))?;
    drop(mdns);
    safe_eprintln!("Connecting to {}…", option.label);
    let peer = addresses
        .iter()
        .fold(EndpointAddr::new(selected.1), |peer, ip| {
            peer.with_ip_addr(*ip)
        });
    Ok(
        timeout(Duration::from_secs(15), endpoint.connect(peer, ALPN))
            .await
            .wrap_err("could not connect; try --internet on both computers")??,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn names(offer: [u8; 32], setup: [u8; 32]) -> (String, String) {
        let (mut a, mut b) = tokio::io::duplex(256);
        let (a, b) = tokio::join!(
            comparison(&mut a, false, &offer),
            comparison(&mut b, true, &setup)
        );
        (a.unwrap(), b.unwrap())
    }

    #[tokio::test]
    async fn both_sides_show_a_fresh_name() {
        let (offer, setup) = names([7; 32], [7; 32]).await;
        assert_eq!(offer, setup);
        // The nonces count, not only the exporter.
        assert_ne!(offer, names([7; 32], [7; 32]).await.0);
    }

    #[tokio::test]
    async fn setup_rejects_a_nonce_chosen_after_its_own() {
        let (mut peer, mut stream) = tokio::io::duplex(256);
        let attack = async {
            let committed = hash(
                b"mise-bootstrap-v2 commitment",
                [&[7; 32], &[1; 32], &[0; 32]],
            );
            peer.write_all(&committed).await.unwrap();
            peer.read_exact(&mut [0; 32]).await.unwrap();
            peer.write_all(&[2; 32]).await.unwrap();
        };
        let (result, ()) = tokio::join!(comparison(&mut stream, true, &[7; 32]), attack);
        assert!(result.unwrap_err().to_string().contains("commitment"));
    }

    #[tokio::test]
    async fn setup_rejects_a_commitment_from_another_connection() {
        let (mut offer, mut setup) = tokio::io::duplex(256);
        let (_, result) = tokio::join!(
            comparison(&mut offer, false, &[7; 32]),
            comparison(&mut setup, true, &[8; 32])
        );
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn offer_keeps_its_nonce_until_setup_sends_one() {
        let (mut peer, mut stream) = tokio::io::duplex(256);
        let offer = tokio::spawn(async move { comparison(&mut stream, false, &[7; 32]).await });
        peer.read_exact(&mut [0; 32]).await.unwrap();
        let mut early = [0; 1];
        let wait = Duration::from_millis(50);
        assert!(timeout(wait, peer.read_exact(&mut early)).await.is_err());
        peer.write_all(&[1; 32]).await.unwrap();
        peer.read_exact(&mut [0; 32]).await.unwrap();
        offer.await.unwrap().unwrap();
    }
}
