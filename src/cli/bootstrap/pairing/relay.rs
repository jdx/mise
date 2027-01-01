//! The room name is public routing information, never proof of identity.
use super::transport;
use futures_util::{SinkExt, StreamExt};
use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl};
use jdx_err::{Result, bail};
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::{
    net::{TcpStream, UdpSocket},
    time::timeout,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

pub(super) fn server_url(endpoint: &str) -> Result<url::Url> {
    let url = url::Url::parse(endpoint)?;
    if !(url.scheme() == "wss"
        || (url.scheme() == "ws" && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))))
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("use a wss:// relay URL without credentials or query parameters");
    }
    Ok(url)
}

pub(super) async fn exchange(
    endpoint: &str,
    invitation: &str,
    setup: bool,
    mode: &RelayMode,
    network: &transport::Network<'_>,
) -> Result<Connection> {
    if invitation.len() > 40
        || invitation.is_empty()
        || !invitation
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        bail!("invalid invitation");
    }
    let mut url = server_url(endpoint)?;
    let role = if setup { "setup" } else { "offer" };
    url.set_path(&format!("/v1/{role}/{invitation}"));
    let cfg = WebSocketConfig::default()
        .max_message_size(Some(512))
        .max_frame_size(Some(512));
    let (mut ws, _) = connect_async_with_config(url.as_str(), Some(cfg), false).await?;
    if setup {
        safe_eprintln!("Invitation for offer    {invitation}");
    }
    if !matches!(next_data(&mut ws).await?,Message::Text(s) if s=="ready") {
        bail!("relay could not connect the two computers");
    }
    let key = iroh::SecretKey::generate();
    // Wait for both peers before probing so the NAT mapping is fresh.
    let candidate = timeout(Duration::from_secs(3), probe())
        .await
        .ok()
        .and_then(Result::ok);
    let port = candidate.as_ref().map(|(_, port)| *port);
    let (id, address): (String, Option<SocketAddr>) = message(
        &mut ws,
        (
            key.public().to_string(),
            port,
            matches!(mode, RelayMode::Default),
        ),
    )
    .await?;
    let id = id.parse::<EndpointId>()?;
    let mut direct = None;
    if let (Some((socket, _)), Some(peer)) = (candidate, address.filter(public_address)) {
        direct = punch(socket, peer, id, key.clone(), setup).await.ok();
    }
    // Both sides must agree on the same transport before closing the room.
    let (connected, origin): (bool, Option<String>) = message(&mut ws, direct.is_some()).await?;
    if let Some(pair) = direct {
        if connected {
            safe_eprintln!("Connected directly without an iroh relay.");
            network.track(pair.0);
            return Ok(pair.1);
        }
        pair.0.close().await;
    }

    safe_eprintln!("Direct connection unavailable. Trying iroh relay…");
    let hosted = origin.is_some();
    let selected = if let Some(origin) = origin {
        if !matches!(mode, RelayMode::Default) {
            bail!("unexpected hosted relay");
        }
        let relay = origin.parse::<RelayUrl>()?;
        if relay.scheme() != "https"
            || relay.host().is_none()
            || !relay.username().is_empty()
            || relay.password().is_some()
            || relay.query().is_some()
            || relay.fragment().is_some()
            || relay.path() != "/"
        {
            bail!("invalid hosted relay");
        }
        super::confirm(
            &format!("Use the fallback relay {relay} supplied by the rendezvous service?"),
            network.deadline,
        )
        .await?;
        let token: String = message(&mut ws, true).await?;
        if token.is_empty()
            || !token
                .bytes()
                .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
        {
            bail!("invalid relay grant");
        }
        RelayMode::Custom(
            RelayMode::custom([relay])
                .relay_map()
                .with_auth_token(token),
        )
    } else {
        mode.clone()
    };
    let local = transport::endpoint(selected.clone(), None, key).await?;
    network.track(local.clone());
    timeout(Duration::from_secs(30), local.online())
        .await
        .map_err(|_| jdx_err::err!("iroh relay unavailable"))?;
    let home = local
        .addr()
        .relay_urls()
        .next()
        .cloned()
        .ok_or_else(|| jdx_err::err!("no home relay"))?;
    let relay: String = if hosted {
        home.to_string()
    } else {
        message(&mut ws, home.to_string()).await?
    };
    let peer = with_relay(EndpointAddr::new(id), &relay, &selected)?;
    drop(ws);
    transport::connect(&local, setup, peer).await
}

pub(super) fn with_relay(
    peer: EndpointAddr,
    value: &str,
    mode: &RelayMode,
) -> Result<EndpointAddr> {
    let relay = value.parse::<RelayUrl>()?;
    if !mode.relay_map().contains(&relay) {
        bail!("unknown iroh relay");
    }
    Ok(peer.with_relay_url(relay))
}

async fn next_data(ws: &mut WebSocketStream<MaybeTlsStream<TcpStream>>) -> Result<Message> {
    while let Some(frame) = ws.next().await {
        match frame? {
            Message::Ping(_) => ws.flush().await?,
            Message::Pong(_) => continue,
            data => return Ok(data),
        }
    }
    bail!("rendezvous closed")
}

async fn message<T: serde::de::DeserializeOwned>(
    ws: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
    value: impl serde::Serialize,
) -> Result<T> {
    ws.send(Message::binary(serde_json::to_vec(&value)?))
        .await?;
    match next_data(ws).await? {
        Message::Binary(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Message::Text(s) if s == "limit" => {
            bail!("relay grant limit reached; try --direct or your own --relay")
        }
        _ => bail!("missing peer information"),
    }
}

async fn probe() -> Result<(UdpSocket, u16)> {
    let server = tokio::net::lookup_host(("stun.cloudflare.com", 3478))
        .await?
        .find(SocketAddr::is_ipv4)
        .ok_or_else(|| jdx_err::err!("STUN unavailable"))?;
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    let addr = stunclient::StunClient::new(server)
        .query_external_address_async(&socket)
        .await?;
    Ok((socket, addr.port()))
}

// An untrusted rendezvous service must not turn a probe into a request to
// localhost, a private network or a well-known service.
fn public_address(addr: &SocketAddr) -> bool {
    let SocketAddr::V4(addr) = addr else {
        return false;
    };
    let ip = addr.ip();
    addr.port() >= 1024
        && !ip.is_loopback()
        && !ip.is_private()
        && !ip.is_link_local()
        && !ip.is_documentation()
        && !matches!(
            ip.octets(),
            [0 | 224..=255, ..] | [100, 64..=127, ..] | [198, 18..=19, ..] | [192, 0, 0, _]
        )
}

async fn punch(
    socket: UdpSocket,
    peer: SocketAddr,
    id: EndpointId,
    key: iroh::SecretKey,
    setup: bool,
) -> Result<(Endpoint, Connection)> {
    let bind = socket.local_addr()?;
    socket.send_to(b"mise-bootstrap", peer).await?;
    // iroh owns its UDP socket. Rebind the same port while the mapping
    // is live. A lost race or a destination-specific NAT uses fallback.
    drop(socket);
    let local = transport::endpoint(RelayMode::Disabled, Some(bind), key).await?;
    match timeout(
        Duration::from_secs(5),
        transport::connect(&local, setup, EndpointAddr::new(id).with_ip_addr(peer)),
    )
    .await
    {
        Ok(Ok(conn)) => Ok((local, conn)),
        _ => {
            local.close().await;
            bail!("direct probe failed")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_untrusted_routes() {
        for addr in [
            "127.0.0.1:9999",
            "10.1.2.3:5555",
            "100.64.0.1:8000",
            "169.254.169.254:8080",
            "1.1.1.1:53",
            "[::1]:8000",
        ] {
            assert!(!public_address(&addr.parse().unwrap()));
        }
        let custom =
            transport::Network::new(true, false, Some("https://relay.example.org:8443"), None)
                .unwrap();
        assert!(custom.internet());
        assert!(
            transport::Network::new(false, false, Some("http://relay.example.org"), None).is_err()
        );
        let peer = EndpointAddr::new(iroh::SecretKey::generate().public());
        assert!(with_relay(peer, "https://relay.example.org", &RelayMode::Default).is_err());
    }

    #[tokio::test]
    async fn direct_with_relays_disabled() -> Result<()> {
        let a = UdpSocket::bind("127.0.0.1:0").await?;
        let b = UdpSocket::bind("127.0.0.1:0").await?;
        let (pa, pb) = (a.local_addr()?, b.local_addr()?);
        let (ka, kb) = (iroh::SecretKey::generate(), iroh::SecretKey::generate());
        let (ia, ib) = (ka.public(), kb.public());
        let ((a, _ca), (b, _cb)) = timeout(Duration::from_secs(10), async {
            tokio::try_join!(punch(a, pb, ib, ka, true), punch(b, pa, ia, kb, false))
        })
        .await??;
        assert!(a.addr().relay_urls().next().is_none() && b.addr().relay_urls().next().is_none());
        Ok(())
    }
}
