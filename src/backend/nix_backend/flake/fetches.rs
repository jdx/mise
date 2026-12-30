//! Downloads for sources that evaluated flake code locks itself
//! (`fetchTarball`, `fetchTree`), as pure Nix allows. The code chooses the
//! URL, so the transport is the boundary: HTTPS only, no credentials, and
//! no private network destination, also after a redirect. A proxy mise's
//! other downloads would use carries the request too, and then the proxy
//! resolves the name and decides where it goes. mise-pkg checks every
//! archive against its pinned hash.
use super::super::install;
use super::cache::Cache;
use super::inputs;
use hyper_util::client::proxy::matcher::{Intercept, Matcher};
use jdix_nix_build::{LockedFetchPolicy, LockedFetches, Request};
use std::collections::HashMap;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::OnceLock;

/// A boxed sender, so every caller names one [LockedFetches] type.
pub(super) type Sender = Box<dyn FnMut(&Request<'_>) -> io::Result<Box<dyn Read>> + Send>;

/// The trees one resolution fetched, kept for planning its local builds.
pub(super) type Fetches<'a> = LockedFetches<'a, Sender>;

/// What the fetcher may do when a fetch has no recording in the cache.
/// Recorded fetches always replay, offline too.
#[derive(Clone, Copy, Debug)]
pub(super) struct Mode {
    offline: bool,
    downloads: bool,
}

impl Mode {
    /// `downloads` is false with --no-build or `nix.local_builds = false`.
    pub(super) fn new(offline: bool, downloads: bool) -> Self {
        Self { offline, downloads }
    }

    fn refusal(self, url: &str) -> Option<io::Error> {
        let message = if self.offline {
            format!("fetching {url} for flake evaluation is disabled in offline mode")
        } else if !self.downloads {
            format!(
                "fetching {url} for flake evaluation is disabled: like other downloads for \
                 local builds, {}",
                super::build::no_local_builds_reason()
            )
        } else {
            return None;
        };
        Some(io::Error::other(message))
    }
}

/// The fetcher for one resolution. Cached fetches replay offline.
pub(super) fn locked(cache: &Cache, mode: Mode) -> Fetches<'_> {
    LockedFetches::new(cache, LockedFetchPolicy::default(), Box::new(sender(mode)))
}

/// Offline fetches with nothing cached, for tests that evaluate nothing
/// that fetches. Leaked so it can outlive any fixture.
// Only the build and import tests use it, which run on x86_64 Linux.
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
pub(super) fn none() -> &'static Fetches<'static> {
    Box::leak(Box::new(locked(
        super::cache::none(),
        Mode::new(true, true),
    )))
}

fn sender(mode: Mode) -> impl FnMut(&Request<'_>) -> io::Result<Box<dyn Read>> {
    let mut transport = Transport::new(mode);
    move |request| {
        transport.send(
            request.url,
            request.headers,
            request.body,
            Answer::default(),
        )
    }
}

/// The sender for flake inputs that are not locked yet, for an online run. Any
/// flake that an input leads to names URLs too, so the same boundary applies.
/// It also reports redirects and the servers' `Link` headers, which name the
/// fixed archive behind a moving one.
pub(super) fn unlocked() -> impl FnMut(&Request<'_>) -> io::Result<Box<dyn Read>> {
    let mut transport = Transport::new(Mode::new(false, true));
    move |request| {
        let answer = Answer {
            final_url: request.final_url,
            link: request.link,
        };
        transport.send(request.url, request.headers, request.body, answer)
    }
}

/// The sender for locked flake inputs that [inputs] has no direct way for, for
/// an online run. `flake.lock` of a trusted project names their URLs. Unlike
/// above, the address must always be checked. Through a proxy mise cannot see
/// it, so there is no request.
pub(super) fn locked_inputs() -> impl FnMut(&Request<'_>) -> io::Result<Box<dyn Read>> {
    let mut transport = Transport::new(Mode::new(false, true));
    transport.clients.direct_only = !proxied_inputs();
    move |request| {
        refuse_secret(request.url)?;
        let answer = Answer {
            // Git goes on at the repository that a redirect leads to.
            final_url: request.final_url,
            link: None,
        };
        transport.send(request.url, request.headers, request.body, answer)
    }
}

/// Refuse a locked URL with user info, or with a parameter that may hold a
/// token. A redirect may have one: the server made it, not the user.
fn refuse_secret(url: &str) -> io::Result<()> {
    if jdix_core::redact::url_has_secret(url) {
        return Err(io::Error::other(
            "its URL contains credentials or a parameter that could be a secret",
        ));
    }
    Ok(())
}

/// Debug builds only: let a proxy carry locked inputs, so that end-to-end tests
/// can stand in for their hosts. Release builds have no such way.
fn proxied_inputs() -> bool {
    #[cfg(debug_assertions)]
    return std::env::var_os("MISE_NIX_TEST_PROXIED_INPUTS").is_some();
    #[cfg(not(debug_assertions))]
    false
}

/// Where to put what the fetcher wants to know besides the body.
#[derive(Clone, Copy, Default)]
struct Answer<'a> {
    /// The URL that answered, after redirects.
    final_url: Option<&'a OnceLock<String>>,
    /// The `Link` headers of every response on the way, one per line.
    link: Option<&'a OnceLock<String>>,
}

impl Answer<'_> {
    fn record(self, url: &reqwest::Url, links: &[String]) {
        if let Some(slot) = self.final_url {
            let _ = slot.set(url.to_string());
        }
        if let Some(slot) = self.link
            && !links.is_empty()
        {
            let _ = slot.set(links.join("\n"));
        }
    }
}

/// The readable `Link` headers of one response.
fn links(headers: &reqwest::header::HeaderMap) -> impl Iterator<Item = String> + '_ {
    headers
        .get_all(reqwest::header::LINK)
        .iter()
        .filter_map(|value| value.to_str().ok().map(str::to_owned))
}

/// mise-pkg evaluates, and so calls this, on a thread of its own. Keep the
/// runtime mise built the fetcher on, since downloads block on it.
struct Transport {
    clients: Clients,
    mode: Mode,
    runtime: Option<tokio::runtime::Handle>,
}

impl Transport {
    fn new(mode: Mode) -> Self {
        Self {
            clients: Clients {
                routes: Some(Matcher::from_system()),
                ..Clients::default()
            },
            mode,
            runtime: tokio::runtime::Handle::try_current().ok(),
        }
    }

    fn send(
        &mut self,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        answer: Answer<'_>,
    ) -> io::Result<Box<dyn Read>> {
        let _runtime = self.runtime.as_ref().map(tokio::runtime::Handle::enter);
        send(&mut self.clients, self.mode, url, headers, body, answer)
    }
}

/// Built on first use, one per route: direct, or through one proxy.
#[derive(Default)]
struct Clients {
    /// Which proxy carries a URL. `None` sends every request direct.
    routes: Option<Matcher>,
    /// Refuse a URL that a proxy would carry.
    direct_only: bool,
    built: HashMap<Option<String>, reqwest::Client>,
}

impl Clients {
    fn route(&self, url: &reqwest::Url) -> Option<Intercept> {
        route(self.routes.as_ref()?, url)
    }

    fn client(&mut self, route: Option<&Intercept>) -> io::Result<&reqwest::Client> {
        Ok(match self.built.entry(route_key(route)) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => entry.insert(guarded(route)?),
        })
    }
}

fn send(
    clients: &mut Clients,
    mode: Mode,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    answer: Answer<'_>,
) -> io::Result<Box<dyn Read>> {
    if let Some(refusal) = mode.refusal(url) {
        return Err(refusal);
    }
    let parsed = reqwest::Url::parse(url).map_err(io::Error::other)?;
    #[cfg(debug_assertions)]
    if headers.is_empty()
        && body.is_none()
        && let Some(served) = fixture(&parsed)
    {
        return served;
    }
    // Module names reach the Go proxy only through reviewed approvals.
    if super::runtime::is_go_proxy(&parsed) {
        return Err(io::Error::other(format!(
            "{url} needs a reviewed public Go module approval"
        )));
    }
    if headers.is_empty() && body.is_none() {
        return fetch(clients, parsed, Kind::Get, answer);
    }
    // Git smart HTTP: only the two read-only upload-pack endpoints, with
    // the protocol headers mise-pkg sets.
    let expected = match body {
        None => GitEndpoint::Refs,
        Some(_) => GitEndpoint::UploadPack,
    };
    if git_endpoint(&parsed) != Some(expected) {
        return Err(io::Error::other(format!("unexpected Git request to {url}")));
    }
    fetch(clients, parsed, Kind::Git(headers, body), answer)
}

/// What a request sends at every hop.
#[derive(Clone, Copy)]
enum Kind<'a> {
    Get,
    /// A Git smart-HTTP request: its protocol headers, and for upload-pack
    /// its body.
    Git(&'a [(&'a str, &'a str)], Option<&'a [u8]>),
}

/// Send `url`, following redirects here rather than in the client, so each
/// hop takes the route the proxy settings give its own URL: a redirect to a
/// `no_proxy` host goes direct, and one from it to a proxied host goes
/// through the proxy. The whole chain, body included, shares one
/// `http_download_timeout`, as when the client followed redirects.
fn fetch(
    clients: &mut Clients,
    mut url: reqwest::Url,
    kind: Kind<'_>,
    answer: Answer<'_>,
) -> io::Result<Box<dyn Read>> {
    use crate::config::{Settings, SettingsExt};
    let deadline = std::time::Instant::now() + Settings::get().http_download_timeout();
    let mut seen = Vec::new();
    for followed in 0.. {
        let left = time_left(deadline, &url)?;
        let route = clients.route(&url);
        check_target(&url, route.as_ref()).map_err(io::Error::other)?;
        if clients.direct_only && route.is_some() {
            return Err(io::Error::other(behind_proxy(&url)));
        }
        let client = clients.client(route.as_ref())?;
        let request = match kind {
            Kind::Get => client.get(url.clone()),
            Kind::Git(headers, body) => inputs::upload_pack(client, url.as_str(), headers, body)?,
        };
        let response = install::respond(request.timeout(left))?;
        seen.extend(links(response.headers()));
        let location = response.headers().get(reqwest::header::LOCATION);
        match next_hop(&url, response.status(), location, kind, followed) {
            Ok(Some(next)) => url = next,
            Ok(None) => {
                let body = install::read(response)?;
                answer.record(&url, &seen);
                return Ok(body);
            }
            Err(reason) => return Err(io::Error::other(reason)),
        }
    }
    unreachable!("next_hop stops after five redirects")
}

fn behind_proxy(url: &reqwest::Url) -> String {
    let host = url.host_str().unwrap_or_default();
    format!(
        "mise does not download flake inputs from {host} through a proxy, because it cannot \
         check which address the proxy connects to. If {host} can be reached without the \
         proxy, add it to no_proxy"
    )
}

/// What remains of a redirect chain's shared timeout.
fn time_left(deadline: std::time::Instant, url: &reqwest::Url) -> io::Result<std::time::Duration> {
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    if left.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{url}: the download timed out across redirects"),
        ));
    }
    Ok(left)
}

/// Where a redirect sends the request next, or `None` for a response that
/// is not one. At most five hops, never to the Go module proxy. A Git
/// request keeps its method and body, so only a 307 or 308 may move an
/// upload-pack request, and every hop must be the same read-only endpoint.
fn next_hop(
    url: &reqwest::Url,
    status: reqwest::StatusCode,
    location: Option<&reqwest::header::HeaderValue>,
    kind: Kind<'_>,
    followed: usize,
) -> Result<Option<reqwest::Url>, String> {
    if !matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
        return Ok(None);
    }
    if matches!(kind, Kind::Git(_, Some(_))) && !matches!(status.as_u16(), 307 | 308) {
        return Err(format!("{url} redirected a Git request with {status}"));
    }
    let next = location
        .and_then(|location| location.to_str().ok())
        .and_then(|location| url.join(location).ok())
        .ok_or_else(|| format!("{url} redirected without a valid Location"))?;
    super::runtime::redirect(&next, followed)?;
    if matches!(kind, Kind::Git(..)) && git_endpoint(url) != git_endpoint(&next) {
        return Err("a Git request was redirected away from upload-pack".to_string());
    }
    Ok(Some(next))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GitEndpoint {
    /// `GET .../info/refs?service=git-upload-pack`
    Refs,
    /// `POST .../git-upload-pack`
    UploadPack,
}

fn git_endpoint(url: &reqwest::Url) -> Option<GitEndpoint> {
    if url.path().ends_with("/info/refs") && url.query() == Some("service=git-upload-pack") {
        Some(GitEndpoint::Refs)
    } else if url.path().ends_with("/git-upload-pack") && url.query().is_none() {
        Some(GitEndpoint::UploadPack)
    } else {
        None
    }
}

/// Debug builds only: serve `https://fixture.invalid/<name>` from the file
/// `<name>` in `MISE_NIX_FETCH_FIXTURES`, so end-to-end tests fetch, record
/// and replay without a network. Offline mode still refuses first. The
/// `.invalid` name never resolves, and release builds have no such path.
#[cfg(debug_assertions)]
fn fixture(url: &reqwest::Url) -> Option<io::Result<Box<dyn Read>>> {
    if url.scheme() != "https" || url.host_str() != Some("fixture.invalid") {
        return None;
    }
    let dir = std::env::var_os("MISE_NIX_FETCH_FIXTURES")?;
    let name = url
        .path()
        .strip_prefix('/')
        .filter(|name| !name.is_empty() && !name.contains('/') && !name.starts_with('.'))?;
    Some(
        std::fs::File::open(std::path::Path::new(&dir).join(name))
            .map(|file| Box::new(file) as Box<dyn Read>),
    )
}

/// Download a URL chosen by evaluated code. A direct connection reaches
/// only public addresses. A request through a proxy, chosen as for mise's
/// other downloads, leaves the destination to the proxy.
pub(super) fn guarded_get(url: reqwest::Url) -> io::Result<Box<dyn Read>> {
    let mut clients = Clients {
        routes: Some(Matcher::from_system()),
        ..Clients::default()
    };
    fetch(&mut clients, url, Kind::Get, Answer::default())
}

/// The proxy that carries `url`: `https_proxy`, else `all_proxy`, in either
/// case and minus the `no_proxy` hosts, then the system settings on macOS
/// and Windows. The same rules reqwest applies to mise's other downloads.
pub(super) fn route(routes: &Matcher, url: &reqwest::Url) -> Option<Intercept> {
    routes.intercept(&url.as_str().parse().ok()?)
}

/// The proxy's own host, which only the client sending through that proxy
/// may resolve to a private address.
fn proxy_host(route: &Intercept) -> Option<String> {
    route.uri().host().map(host_name)
}

/// A host as names compare: no IPv6 brackets, no trailing dot, lowercase.
fn host_name(host: &str) -> String {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase()
}

/// Which proxy a route goes through, as clients are keyed.
fn route_key(route: Option<&Intercept>) -> Option<String> {
    route.map(|route| route.uri().to_string())
}

pub(super) fn reqwest_proxy(route: &Intercept) -> io::Result<reqwest::Proxy> {
    let mut url = reqwest::Url::parse(&route.uri().to_string()).map_err(io::Error::other)?;
    // A SOCKS proxy takes its credentials from the URL. They arrive
    // decoded, and the setters encode everything but `%`.
    if let Some((user, password)) = route.raw_auth() {
        url.set_username(&user.replace('%', "%25"))
            .and_then(|()| url.set_password(Some(&password.replace('%', "%25"))))
            .map_err(|()| io::Error::other("invalid proxy credentials"))?;
    }
    let proxy = reqwest::Proxy::all(url.as_str()).map_err(io::Error::other)?;
    Ok(match route.basic_auth() {
        Some(auth) => proxy.custom_http_auth(auth.clone()),
        None => proxy,
    })
}

/// A client for one route. With a route, every request goes through that
/// proxy. Redirects are left to [fetch].
fn guarded(route: Option<&Intercept>) -> io::Result<reqwest::Client> {
    let configured = route.map(reqwest_proxy).transpose()?;
    let resolver = PublicOnly {
        proxy: route.and_then(proxy_host),
    };
    mise_tls::build_client(|| {
        let builder = install::client_builder()
            .https_only(true)
            // FlakeHub, SourceHut and others refuse a request without one. These
            // hosts learn less than those of mise's other downloads: no platform
            // and no shell.
            .user_agent(concat!("mise/", env!("CARGO_PKG_VERSION")))
            .dns_resolver(resolver.clone());
        match &configured {
            Some(configured) => builder.proxy(configured.clone()),
            None => builder.no_proxy(),
        }
    })
    .map_err(io::Error::other)
}

/// [check_destination], and through a proxy never the proxy's own host:
/// only the connection to the proxy may resolve its name privately.
fn check_target(url: &reqwest::Url, route: Option<&Intercept>) -> Result<(), String> {
    check_proxied(url, route.and_then(proxy_host).as_deref())
}

fn check_proxied(url: &reqwest::Url, proxy: Option<&str>) -> Result<(), String> {
    check_destination(url)?;
    match (proxy, url.host_str().map(host_name)) {
        (Some(proxy), Some(host)) if host == proxy => Err(format!("{url} is the configured proxy")),
        _ => Ok(()),
    }
}

/// Refuse non-HTTPS URLs, credentials and private address literals. Names
/// are checked when they resolve.
pub(super) fn check_destination(url: &reqwest::Url) -> Result<(), String> {
    if url.scheme() != "https" {
        return Err(format!("{url} is not an HTTPS URL"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!("{url} contains credentials"));
    }
    let literal = match url.host() {
        Some(url::Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
        Some(url::Host::Domain(_)) => None,
        None => return Err(format!("{url} has no host")),
    };
    match literal {
        Some(ip) if !is_public(ip) => Err(format!("{url} is a private network destination")),
        _ => Ok(()),
    }
}

/// Resolves names to public addresses only. In a client that sends through
/// a proxy, the proxy's own name is the exception: a proxy is often on the
/// local network, and through it no other name is resolved here. A direct
/// client has no exception.
#[derive(Clone, Default)]
struct PublicOnly {
    proxy: Option<String>,
}

impl reqwest::dns::Resolve for PublicOnly {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let proxy = self.proxy.as_deref() == Some(host_name(name.as_str()).as_str());
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|addr| proxy || is_public(addr.ip()))
                .collect();
            if addrs.is_empty() {
                return Err(
                    io::Error::other(format!("{host} has no public network address")).into(),
                );
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Whether evaluated code may reach `ip`: not loopback, private, link-local,
/// shared, reserved, documentation or multicast space.
pub(super) fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return public_v4(v4);
            }
            let s = ip.segments();
            // Well-known NAT64 (64:ff9b::/96) embeds an IPv4 address.
            if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                let [a, b] = s[6].to_be_bytes();
                let [c, d] = s[7].to_be_bytes();
                return public_v4(Ipv4Addr::new(a, b, c, d));
            }
            // IPv4-translated (::ffff:0:0:0/96) embeds an IPv4 address.
            if s[..6] == [0, 0, 0, 0, 0xffff, 0] {
                let [a, b] = s[6].to_be_bytes();
                let [c, d] = s[7].to_be_bytes();
                return public_v4(Ipv4Addr::new(a, b, c, d));
            }
            // 6to4 (2002::/16) embeds an IPv4 address in segments 1..3.
            if s[0] == 0x2002 {
                let [a, b] = s[1].to_be_bytes();
                let [c, d] = s[2].to_be_bytes();
                return public_v4(Ipv4Addr::new(a, b, c, d));
            }
            // Teredo (2001:0000::/32) embeds server IPv4 in segments 2..4 and
            // bitwise-inverted client IPv4 in segments 6..8.
            if s[0] == 0x2001 && s[1] == 0x0000 {
                let [sa, sb] = s[2].to_be_bytes();
                let [sc, sd] = s[3].to_be_bytes();
                let [ca, cb] = (!s[6]).to_be_bytes();
                let [cc, cd] = (!s[7]).to_be_bytes();
                return public_v4(Ipv4Addr::new(sa, sb, sc, sd))
                    && public_v4(Ipv4Addr::new(ca, cb, cc, cd));
            }
            !(ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // unique local
                || (s[0] & 0xffc0) == 0xfe80 // link-local
                || (s[0] & 0xffc0) == 0xfec0 // site-local
                || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
                || (s[0] == 0x3fff && s[1] < 0x1000) // documentation (RFC 9637)
                || (s[0] == 0x2001 && s[1] == 0x0002 && s[2] == 0) // benchmarking
                || (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 1) // local-use NAT64
                || (s[0] == 0x0100 && s[1..4] == [0, 0, 0]) // discard-only
                || s[..6] == [0, 0, 0, 0, 0, 0]) // IPv4-compatible
        }
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || a == 0
        || (a == 100 && (b & 0xc0) == 64) // shared address space
        || (a == 192 && b == 0 && c == 0) // IETF protocol assignments
        || (a == 198 && (b & 0xfe) == 18) // benchmarking
        || a >= 240) // reserved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluation_threads_send_through_the_runtime_that_built_the_fetcher() {
        // mise builds the fetcher on its runtime. mise-pkg evaluates, and so
        // calls it, on a thread of its own with no runtime context.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let mut transport = runtime.block_on(async { Transport::new(Mode::new(false, true)) });
        // A proxy in the test environment would carry the request instead.
        transport.clients.routes = None;
        let result = std::thread::spawn(move || {
            // localhost passes the URL checks, so the request reaches the
            // resolver, which refuses it without using the network.
            let url = "https://localhost/source.tar.gz";
            transport
                .send(url, &[], None, Answer::default())
                .map(drop)
                .map_err(|error| {
                    let mut text = error.to_string();
                    let mut source = std::error::Error::source(&error);
                    while let Some(cause) = source {
                        text = format!("{text}: {cause}");
                        source = cause.source();
                    }
                    text
                })
        })
        .join()
        .expect("the evaluation thread must not panic");
        let error = result.unwrap_err();
        assert!(error.contains("no public network address"), "{error}");
    }

    #[test]
    fn an_answer_keeps_every_link_header_and_the_last_url() {
        use reqwest::header::{HeaderMap, HeaderValue, LINK};
        let immutable = "<https://releases.example/1.tar.xz>; rel=\"immutable\"";
        let mut redirect = HeaderMap::new();
        redirect.append(LINK, HeaderValue::from_static("<https://a.example>; rel=x"));
        redirect.append(LINK, HeaderValue::from_str(immutable).unwrap());
        let seen: Vec<String> = links(&redirect).chain(links(&HeaderMap::new())).collect();
        let (final_url, link) = (OnceLock::new(), OnceLock::new());
        let answer = Answer {
            final_url: Some(&final_url),
            link: Some(&link),
        };
        let url = reqwest::Url::parse("https://b.example/x").unwrap();
        answer.record(&url, &seen);
        assert_eq!(final_url.get().unwrap(), "https://b.example/x");
        let expected = format!("<https://a.example>; rel=x\n{immutable}");
        assert_eq!(link.get(), Some(&expected));
        // No header at all is not an empty one.
        let none = OnceLock::new();
        let answer = Answer {
            final_url: None,
            link: Some(&none),
        };
        answer.record(&url, &[]);
        assert!(none.get().is_none());
    }

    #[test]
    fn only_public_addresses_are_reachable() {
        for ip in [
            "1.1.1.1",
            "140.82.112.3",
            "2606:4700::1111",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
            "::ffff:0:8.8.8.8",
            "2002:0808:0808::1",
            "2001:0000:0808:0808:0000:0000:f7f7:f7f7",
            // Just outside each special-use range below.
            "64:ff9b:2::1",
            "2001:3::1",
            "3fff:1000::1",
            "100:0:0:1::1",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "192.0.0.8",
            "198.18.0.1",
            "203.0.113.5",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fd00::1",
            "fe80::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::a00:1",
            "64:ff9b:1::a00:1",
            "64:ff9b:1:ffff::1",
            "2001:2::1",
            "2001:2:0:ffff::1",
            "3fff::1",
            "3fff:fff::1",
            "100::1",
            "::10.0.0.1",
            "::ffff:0:127.0.0.1",
            "::ffff:0:10.0.0.1",
            "2002:7f00:0001::1",
            "2002:0a00:0001::1",
            "2001:0000:0a00:0001:0000:0000:f7f7:f7f7",
            "2001:0000:0808:0808:0000:0000:f5ff:fffe",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn git_endpoints_are_the_two_read_only_upload_pack_urls() {
        let endpoint = |url: &str| git_endpoint(&reqwest::Url::parse(url).unwrap());
        let refs = "https://example.com/repo.git/info/refs?service=git-upload-pack";
        assert_eq!(endpoint(refs), Some(GitEndpoint::Refs));
        let pack = "https://mirror.example/repo.git/git-upload-pack";
        assert_eq!(endpoint(pack), Some(GitEndpoint::UploadPack));
        for other in [
            "https://example.com/repo.git/info/refs?service=git-receive-pack",
            "https://example.com/repo.git/git-receive-pack",
            "https://example.com/repo.git/git-upload-pack?x=1",
            "https://example.com/collect",
        ] {
            assert_eq!(endpoint(other), None, "{other}");
        }
    }

    #[test]
    fn destinations_need_https_without_credentials_or_private_literals() {
        let check = |url: &str| check_destination(&reqwest::Url::parse(url).unwrap());
        assert!(check("https://example.com/a.tar.gz").is_ok());
        assert!(check("https://[2606:4700::1111]/x").is_ok());
        for url in [
            "http://example.com/a.tar.gz",
            "https://user:pw@example.com/a.tar.gz",
            "https://user@example.com/a.tar.gz",
            "https://127.0.0.1/x",
            "https://[::1]/x",
            "https://169.254.169.254/latest/meta-data",
            "https://[::ffff:10.0.0.1]/x",
        ] {
            assert!(check(url).is_err(), "{url}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_name_with_only_private_addresses_is_refused() {
        use reqwest::dns::Resolve;
        let name: reqwest::dns::Name = "localhost".parse().unwrap();
        let err = match PublicOnly::default().resolve(name).await {
            Ok(_) => panic!("localhost resolved to a public address"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains("no public network address"), "{err}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_configured_proxy_carries_the_request() {
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let proxy = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            io::BufReader::new(&stream).read_line(&mut line).unwrap();
            (&stream)
                .write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n")
                .unwrap();
            line
        });
        // Named, so the proxy's own private address must resolve.
        let routes = Matcher::builder()
            .all(format!("http://localhost:{port}"))
            .build();
        let target = reqwest::Url::parse("https://example.invalid/source.tar.gz").unwrap();
        let route = route(&routes, &target).expect("the proxy carries it");
        check_target(&target, Some(&route)).unwrap();
        let sent = guarded(Some(&route)).unwrap().get(target).send().await;
        assert!(sent.is_err(), "the proxy refused the tunnel");
        assert_eq!(
            proxy.join().unwrap().trim_end(),
            "CONNECT example.invalid:443 HTTP/1.1"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_direct_connection_needs_a_public_address_even_to_the_proxy_host() {
        // The proxy is localhost, and no_proxy sends localhost itself direct.
        let routes = Matcher::builder()
            .all("http://localhost:9")
            .no("localhost")
            .build();
        let target = reqwest::Url::parse("https://localhost:8443/").unwrap();
        let route = route(&routes, &target);
        assert!(route.is_none(), "no_proxy sends it direct");
        check_target(&target, None).unwrap();
        let err = guarded(None).unwrap().get(target).send().await.unwrap_err();
        let chain = std::iter::successors(Some(&err as &dyn std::error::Error), |e| e.source())
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(": ");
        assert!(chain.contains("no public network address"), "{chain}");
    }

    #[test]
    fn each_redirect_takes_the_route_of_its_own_url() {
        let routes = Matcher::builder()
            .all("http://proxy.example:3128")
            .no("mirror.example")
            .build();
        let url = |url: &str| reqwest::Url::parse(url).unwrap();
        let found = reqwest::StatusCode::FOUND;
        let location = |to: &str| reqwest::header::HeaderValue::from_str(to).unwrap();
        // From a no_proxy host to a proxied one, and back.
        let start = url("https://mirror.example/a.tar.gz");
        assert!(route(&routes, &start).is_none());
        let next = next_hop(
            &start,
            found,
            Some(&location("https://github.com/a")),
            Kind::Get,
            0,
        )
        .unwrap()
        .unwrap();
        assert!(route(&routes, &next).is_some());
        let back = next_hop(
            &next,
            found,
            Some(&location("//mirror.example/b")),
            Kind::Get,
            1,
        )
        .unwrap()
        .unwrap();
        assert_eq!(back.as_str(), "https://mirror.example/b");
        assert!(route(&routes, &back).is_none());
        // Not a redirect, too many, or to the Go module proxy.
        assert_eq!(
            next_hop(&start, reqwest::StatusCode::OK, None, Kind::Get, 0),
            Ok(None)
        );
        let far = next_hop(&start, found, Some(&location("/b")), Kind::Get, 5).unwrap_err();
        assert!(far.contains("too many"), "{far}");
        assert!(next_hop(&start, found, None, Kind::Get, 0).is_err());
        let go = location("https://proxy.golang.org/x/@v/list");
        assert!(next_hop(&start, found, Some(&go), Kind::Get, 0).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_locked_input_is_not_requested_through_a_proxy() {
        // Nobody answers there, so a request would not fail with this reason.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        tokio::task::spawn_blocking(move || {
            let mut clients = Clients {
                routes: Some(Matcher::builder().all(proxy).no("localhost").build()),
                direct_only: true,
                ..Clients::default()
            };
            let mut fail = |url: &str| {
                let mode = Mode::new(false, true);
                match send(&mut clients, mode, url, &[], None, Answer::default()) {
                    Ok(_) => panic!("{url} was sent"),
                    Err(err) => jdx_err::Report::from(err),
                }
            };
            let err = fail("https://example.invalid/a.tar.gz?sha=1").to_string();
            assert!(
                err.contains("from example.invalid through a proxy"),
                "{err}"
            );
            // A direct one is, but only to a public address.
            let err = format!("{:#}", fail("https://localhost/a.tar.gz"));
            assert!(err.contains("no public network address"), "{err}");
        })
        .await
        .unwrap();
        assert!(listener.accept().is_err(), "the proxy was asked");
    }

    #[test]
    fn a_locked_input_with_a_secret_in_its_url_is_not_requested() {
        for url in [
            "https://user:hunter2@example.org/a.tar.gz",
            "https://hunter2@example.org/a.tar.gz",
            "https://example.org/a.tar.gz?private_token=hunter2",
            "https://example.org/a.tar.gz?sha=1&token=hunter2",
        ] {
            let err = refuse_secret(url).unwrap_err().to_string();
            assert!(!err.contains("hunter2"), "{err}");
        }
        for url in [
            "https://gitlab.com/api/v4/projects/a%2Fb/repository/archive.tar.gz?sha=1",
            "https://api.flakehub.com/f/pinned/NixOS/nixpkgs/0.1.1%2Brev-1/2/source.tar.gz",
            "https://codeberg.org/a/b/info/refs?service=git-upload-pack",
            "https://git.sr.ht/~a/b/archive/1.tar.gz",
            "https://example.org/a.tar.gz?rev=1&revCount=2",
        ] {
            refuse_secret(url).unwrap();
        }
    }

    #[test]
    fn a_redirect_chain_shares_one_timeout() {
        let url = reqwest::Url::parse("https://example.com/a").unwrap();
        let now = std::time::Instant::now();
        let left = time_left(now + std::time::Duration::from_secs(60), &url).unwrap();
        assert!(left <= std::time::Duration::from_secs(60) && !left.is_zero());
        let err = time_left(now, &url).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn a_git_redirect_keeps_its_endpoint_method_and_body() {
        let url = reqwest::Url::parse("https://example.com/r.git/git-upload-pack").unwrap();
        let moved = reqwest::header::HeaderValue::from_static(
            "https://mirror.example/r.git/git-upload-pack",
        );
        let away = reqwest::header::HeaderValue::from_static("https://mirror.example/r.git/other");
        let post = Kind::Git(&[], Some(b"0000"));
        let temporary = reqwest::StatusCode::TEMPORARY_REDIRECT;
        assert!(
            next_hop(&url, temporary, Some(&moved), post, 0)
                .unwrap()
                .is_some()
        );
        // A 302 would turn the POST into a GET without its body.
        assert!(next_hop(&url, reqwest::StatusCode::FOUND, Some(&moved), post, 0).is_err());
        let err = next_hop(&url, temporary, Some(&away), post, 0).unwrap_err();
        assert!(err.contains("away from upload-pack"), "{err}");
    }

    #[test]
    fn a_proxied_request_never_targets_the_proxy_itself() {
        let routes = Matcher::builder().all("http://Proxy.Example:3128").build();
        let target = reqwest::Url::parse("https://proxy.example:8443/x").unwrap();
        let route = route(&routes, &target).expect("the proxy carries it");
        assert_eq!(proxy_host(&route).as_deref(), Some("proxy.example"));
        for target in [
            target,
            reqwest::Url::parse("https://PROXY.example.:443/x").unwrap(),
        ] {
            let err = check_target(&target, Some(&route)).unwrap_err();
            assert!(err.contains("configured proxy"), "{err}");
        }
        let other = reqwest::Url::parse("https://example.com/x").unwrap();
        check_target(&other, Some(&route)).unwrap();
    }

    #[test]
    fn offline_disabled_and_unexpected_requests_never_reach_the_network() {
        let mut clients = Clients::default();
        let mut send_in =
            |mode, url: &str, headers: &[(&str, &str)], body: Option<&[u8]>| match send(
                &mut clients,
                mode,
                url,
                headers,
                body,
                Answer::default(),
            ) {
                Ok(_) => panic!("{url} was sent"),
                Err(err) => err.to_string(),
            };
        let err = send_in(
            Mode::new(true, true),
            "https://example.com/a.tar.gz",
            &[],
            None,
        );
        assert!(err.contains("disabled in offline mode"), "{err}");
        // --no-build and nix.local_builds = false stop downloads too.
        let err = send_in(
            Mode::new(false, false),
            "https://example.com/a.tar.gz",
            &[],
            None,
        );
        assert!(err.contains("--no-build"), "{err}");
        let mut fail = |url: &str, headers: &[(&str, &str)], body: Option<&[u8]>, offline| {
            send_in(Mode::new(offline, true), url, headers, body)
        };
        assert!(fail("http://example.com/a.tar.gz", &[], None, false).contains("HTTPS"));
        let err = fail("https://Proxy.Golang.org./x/@v/list", &[], None, false);
        assert!(err.contains("Go module approval"), "{err}");
        let git = [("Git-Protocol", "version=2")];
        let err = fail("https://example.com/repo/archive.tar.gz", &git, None, false);
        assert!(err.contains("unexpected Git request"), "{err}");
        let err = fail(
            "https://example.com/repo/info/refs?service=x",
            &git,
            None,
            false,
        );
        assert!(err.contains("unexpected Git request"), "{err}");
        // Every refusal came before a client was built.
        assert!(clients.built.is_empty());
    }
}
