//! Downloads for sources that evaluated flake code locks itself
//! (such as `fetchTarball` and `fetchTree`), as pure Nix allows. The code chooses the
//! URL, so the transport is the boundary: HTTPS only, no credentials, and
//! no private network destination, also after a redirect. A proxy mise's
//! other downloads would use carries the request too, and then the proxy
//! resolves the name and decides where it goes. jdix checks every
//! download against its pinned hash or Git commit, except the archive of a GitHub
//! commit without a `narHash`. With --no-build or `nix.local_builds = false`,
//! that one is not downloaded. Fixed-output derivations are builds and don't
//! come this way.
use super::super::install;
use super::cache::Cache;
use super::inputs;
use hyper_util::client::proxy::matcher::{Intercept, Matcher};
use jdix_nix_build::{
    FetchedArchive, LockedFetch, LockedFetchPolicy, LockedFetcher, LockedFetches, Request,
};
use std::cell::Cell;
use std::collections::HashMap;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::OnceLock;

/// A boxed sender, so every caller names one [LockedFetches] type.
pub(super) type Sender = Box<dyn FnMut(&Request<'_>) -> io::Result<Box<dyn Read>> + Send>;

/// The trees one resolution fetched, kept for planning its local builds.
pub(super) struct Fetches<'a> {
    sources: LockedFetches<'a, Sender>,
}

impl<'a> Fetches<'a> {
    pub(super) fn sources(&self) -> &LockedFetches<'a, Sender> {
        &self.sources
    }
}

/// What is known about the request that [Fetches] makes on this thread.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Contents {
    /// Nothing. A transport that needs to know sends nothing.
    Unknown,
    /// jdix checks what comes back.
    Checked,
    Unchecked,
    /// It was unchecked, and the transport sent nothing.
    Refused,
}

thread_local! {
    // The transport sees only a URL, and that of a GitHub commit is the same with and
    // without a hash. jdix calls it on the thread that asks for the source.
    static CONTENTS: Cell<Contents> = const { Cell::new(Contents::Unknown) };
}

impl LockedFetcher for Fetches<'_> {
    fn fetch(&self, request: &LockedFetch) -> Result<FetchedArchive<'_>, String> {
        CONTENTS.set(contents(request));
        let fetched = self.sources.fetch(request);
        let refused = CONTENTS.replace(Contents::Unknown) == Contents::Refused;
        fetched.map_err(|err| {
            if !refused {
                return err;
            }
            format!(
                "{request} has no content hash, so mise couldn't check the download, and {}. \
                 Add its hash to the flake's code, as `narHash = \"sha256-...\"` for \
                 fetchTree or `?narHash=sha256-...` for getFlake, or allow local builds",
                super::build::no_local_builds_reason()
            )
        })
    }
}

/// Whether jdix checks what `request` gets. The ID of a Git commit covers every
/// tree, file and submodule in it. GitHub's archive of a commit has nothing like it.
fn contents(request: &LockedFetch) -> Contents {
    match request {
        LockedFetch::Tarball { .. }
        | LockedFetch::File { .. }
        | LockedFetch::Url { .. }
        | LockedFetch::Git { .. }
        | LockedFetch::GitHub {
            nar_hash: Some(_), ..
        } => Contents::Checked,
        _ => Contents::Unchecked,
    }
}

/// What the fetcher may do when a fetch has no recording in the cache.
/// Recorded fetches always replay, offline too.
#[derive(Clone, Copy, Debug)]
pub(super) struct Mode {
    offline: bool,
    local_builds: bool,
}

impl Mode {
    /// `local_builds` is false with --no-build or `nix.local_builds = false`. Then only
    /// sources whose contents are checked are downloaded.
    pub(super) fn new(offline: bool, local_builds: bool) -> Self {
        Self {
            offline,
            local_builds,
        }
    }

    fn refusal(self, url: &str) -> Option<io::Error> {
        let reason = if self.offline {
            "offline mode"
        } else if !self.local_builds && CONTENTS.get() != Contents::Checked {
            CONTENTS.set(Contents::Refused);
            "this mode without a content hash"
        } else {
            return None;
        };
        Some(io::Error::other(format!(
            "fetching {url} for flake evaluation is disabled in {reason}"
        )))
    }
}

/// The fetcher for one resolution. Cached fetches replay offline.
pub(super) fn locked(cache: &Cache, mode: Mode) -> Fetches<'_> {
    let mut send = sender(Transport::new(mode));
    // An evaluation error keeps only the text of this one.
    let send = move |request: &Request<'_>| send(request).map_err(with_causes);
    Fetches {
        sources: LockedFetches::new(cache, LockedFetchPolicy::default(), Box::new(send)),
    }
}

/// `err` with its causes in its own text.
fn with_causes(err: io::Error) -> io::Error {
    let first = std::error::Error::source(&err);
    if first.is_none() {
        return err;
    }
    let causes = std::iter::successors(first, |cause| cause.source());
    let text = causes.fold(err.to_string(), |text, cause| format!("{text}: {cause}"));
    io::Error::new(err.kind(), text)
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

fn sender(mut transport: Transport) -> impl FnMut(&Request<'_>) -> io::Result<Box<dyn Read>> {
    move |request| {
        let answer = Answer {
            // Git goes on at the repository that a redirect leads to.
            final_url: request.final_url,
            link: None,
        };
        transport.send(request.url, request.headers, request.body, answer)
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
    let mut send = sender(transport);
    move |request| {
        refuse_secret(request.url)?;
        send(request)
    }
}

/// Send one Git request for a source of a local build, whose derivation pins the result by
/// hash. The boundary is that of [guarded_get], which gets the other sources: the
/// derivation names the URL, so a direct connection reaches only public addresses, and
/// there is no login. Behind a proxy, the proxy decides where the request goes.
pub(super) fn guarded_git(request: &Request<'_>) -> io::Result<Box<dyn Read>> {
    refuse_secret(request.url)?;
    sender(Transport::new(Mode::new(false, true)))(request)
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

/// mise-pkg evaluates, and so calls this, on a thread of its own.
struct Transport {
    clients: Clients,
    mode: Mode,
}

impl Transport {
    fn new(mode: Mode) -> Self {
        Self {
            clients: Clients {
                routes: Some(Matcher::from_system()),
                ..Clients::default()
            },
            mode,
        }
    }

    fn send(
        &mut self,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        answer: Answer<'_>,
    ) -> io::Result<Box<dyn Read>> {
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
    network: Network,
    built: HashMap<Option<String>, reqwest::Client>,
}

impl Clients {
    fn route(&self, url: &reqwest::Url) -> Option<Intercept> {
        route(self.routes.as_ref()?, url)
    }

    fn client(&mut self, route: Option<&Intercept>) -> io::Result<&reqwest::Client> {
        Ok(match self.built.entry(route_key(route)) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(guarded(route, self.network)?)
            }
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
        check_target(&url, route.as_ref(), clients.network).map_err(io::Error::other)?;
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
        "mise does not download this flake input from {host} through a proxy, because it cannot \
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
fn guarded(route: Option<&Intercept>, network: Network) -> io::Result<reqwest::Client> {
    let configured = route.map(reqwest_proxy).transpose()?;
    let resolver = PublicOnly {
        proxy: route.and_then(proxy_host),
        network,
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
fn check_target(
    url: &reqwest::Url,
    route: Option<&Intercept>,
    network: Network,
) -> Result<(), String> {
    check_destination(url, network)?;
    match (route.and_then(proxy_host), url.host_str().map(host_name)) {
        (Some(proxy), Some(host)) if host == proxy => Err(format!("{url} is the configured proxy")),
        _ => Ok(()),
    }
}

/// Refuse non-HTTPS URLs, credentials and addresses that are private or in the
/// user's own network. Names are checked when they resolve.
fn check_destination(url: &reqwest::Url, network: Network) -> Result<(), String> {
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
        Some(ip) => reachable(&ip.to_string(), std::iter::once(ip), (network.own)()).map(drop),
        None => Ok(()),
    }
}

type Lookup = std::pin::Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send>>;

/// What the address checks ask the system. Tests give their own answers.
#[derive(Clone, Copy)]
struct Network {
    lookup: fn(String) -> Lookup,
    own: fn() -> io::Result<Vec<OwnNetwork>>,
}

impl Default for Network {
    fn default() -> Self {
        Self {
            lookup: |host| {
                Box::pin(
                    async move { Ok(tokio::net::lookup_host((host.as_str(), 0)).await?.collect()) },
                )
            },
            own: own_networks,
        }
    }
}

/// Resolves names only to public addresses outside the user's own network. In a
/// client that sends through a proxy, the proxy's own name is the exception: a
/// proxy is often on the local network, and through it no other name is resolved
/// here. A direct client has no exception.
#[derive(Clone, Default)]
struct PublicOnly {
    proxy: Option<String>,
    network: Network,
}

impl reqwest::dns::Resolve for PublicOnly {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let proxy = self.proxy.as_deref() == Some(host_name(name.as_str()).as_str());
        let network = self.network;
        Box::pin(async move {
            let host = name.as_str().to_owned();
            // With the scope of a link-local address, which a proxy can have.
            let mut found = (network.lookup)(host.clone()).await?;
            if !proxy {
                let ips = found.iter().map(SocketAddr::ip);
                let allowed = reachable(&host, ips, (network.own)()).map_err(io::Error::other)?;
                found.retain(|addr| allowed.contains(&addr.ip()));
            }
            Ok(Box::new(found.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Whether evaluated code may reach `ip`: not loopback, private, link-local,
/// shared, reserved, documentation or multicast space.
pub(super) fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => {
            let embedded = embedded_v4(ip);
            if !embedded.is_empty() {
                return embedded.into_iter().all(public_v4);
            }
            let s = ip.segments();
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

/// The IPv4 addresses that a gateway or tunnel takes from `ip`.
fn embedded_v4(ip: Ipv6Addr) -> Vec<Ipv4Addr> {
    let s = ip.segments();
    let v4 = |high: u16, low: u16| Ipv4Addr::from(u32::from(high) << 16 | u32::from(low));
    match s {
        // Mapped (::ffff:0:0/96), IPv4-translated (::ffff:0:0:0/96) and
        // well-known NAT64 (64:ff9b::/96).
        [0, 0, 0, 0, 0, 0xffff, a, b]
        | [0, 0, 0, 0, 0xffff, 0, a, b]
        | [0x64, 0xff9b, 0, 0, 0, 0, a, b] => vec![v4(a, b)],
        // 6to4 (2002::/16).
        [0x2002, a, b, ..] => vec![v4(a, b)],
        // Teredo (2001:0000::/32): the server, and the client with its bits inverted.
        [0x2001, 0, a, b, _, _, c, d] => vec![v4(a, b), v4(!c, !d)],
        _ => Vec::new(),
    }
}

/// The addresses that one of this computer's interfaces reaches directly.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OwnNetwork {
    interface: String,
    ip: IpAddr,
    /// Only the bits of the network, or all of them for just [Self::ip].
    mask: u128,
}

impl OwnNetwork {
    fn new(interface: &str, ip: IpAddr, mask: Option<IpAddr>) -> io::Result<Self> {
        let mask = match mask {
            Some(mask) if mask.is_ipv4() == ip.is_ipv4() => bits(mask),
            _ => {
                let text = format!("{ip} of {interface} has no readable netmask");
                return Err(io::Error::other(text));
            }
        };
        // Every address is in a network without any bits.
        let mask = if mask == 0 { u128::MAX } else { mask };
        let interface = interface.to_owned();
        Ok(Self {
            interface,
            ip,
            mask,
        })
    }

    /// What an interface with `ip` reaches. If it has a `peer`, the other end of the
    /// connection, Linux applies the mask to that address.
    fn of(
        interface: &str,
        ip: IpAddr,
        peer: Option<IpAddr>,
        mask: Option<IpAddr>,
    ) -> io::Result<Vec<Self>> {
        std::iter::once(ip)
            .chain(peer)
            .map(|ip| Self::new(interface, ip, mask))
            .collect()
    }

    fn has(&self, ip: IpAddr) -> bool {
        self.ip.is_ipv4() == ip.is_ipv4() && bits(self.ip) & self.mask == bits(ip) & self.mask
    }
}

impl std::fmt::Display for OwnNetwork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let first = bits(self.ip) & self.mask;
        let (first, width) = match self.ip {
            IpAddr::V4(_) => (IpAddr::V4(Ipv4Addr::from_bits(first as u32)), 32),
            IpAddr::V6(_) => (IpAddr::V6(Ipv6Addr::from_bits(first)), 128),
        };
        let length = self.mask.count_ones().min(width);
        write!(
            f,
            "{first}/{length} of network interface {}",
            self.interface
        )
    }
}

fn bits(ip: IpAddr) -> u128 {
    match ip {
        IpAddr::V4(ip) => u128::from(ip.to_bits()),
        IpAddr::V6(ip) => ip.to_bits(),
    }
}

/// The networks of this computer as they are now: one can come and go while mise
/// runs, so nothing keeps them.
fn own_networks() -> io::Result<Vec<OwnNetwork>> {
    use nix::{ifaddrs::getifaddrs, sys::socket::SockaddrStorage};
    let ip = |addr: &SockaddrStorage| {
        let v4 = addr.as_sockaddr_in().map(|addr| IpAddr::V4(addr.ip()));
        v4.or_else(|| addr.as_sockaddr_in6().map(|addr| IpAddr::V6(addr.ip())))
    };
    let mut found = Vec::new();
    for interface in getifaddrs()? {
        // Others, such as hardware addresses, are no destination.
        let Some(address) = interface.address.as_ref().and_then(ip) else {
            continue;
        };
        let mask = interface.netmask.as_ref().and_then(ip);
        // Without the point-to-point flag, Linux gives a peer in the place of the
        // broadcast address. A real broadcast address is in the range anyway.
        let peer = interface.destination.or(interface.broadcast);
        let peer = peer.as_ref().and_then(ip);
        let name = &interface.interface_name;
        found.extend(OwnNetwork::of(name, address, peer, mask)?);
    }
    if found.is_empty() {
        return Err(io::Error::other("no interface has an address"));
    }
    Ok(found)
}

/// The one of `own` that `ip`, or an IPv4 address in it, is in.
fn own_network(ip: IpAddr, own: &[OwnNetwork]) -> Option<&OwnNetwork> {
    let embedded = match ip {
        IpAddr::V4(_) => Vec::new(),
        IpAddr::V6(ip) => embedded_v4(ip),
    };
    let mut all = std::iter::once(ip).chain(embedded.into_iter().map(IpAddr::V4));
    all.find_map(|ip| own.iter().find(|network| network.has(ip)))
}

/// Those of `addrs`, the addresses of `host`, that a direct connection may go
/// to, or why there is none. Nothing is allowed if `own` could not be read.
fn reachable(
    host: &str,
    addrs: impl Iterator<Item = IpAddr>,
    own: io::Result<Vec<OwnNetwork>>,
) -> Result<Vec<IpAddr>, String> {
    let public: Vec<IpAddr> = addrs.filter(|ip| is_public(*ip)).collect();
    let Some(first) = public.first() else {
        return Err(format!("{host} has no public network address"));
    };
    let own = own.map_err(|err| {
        format!(
            "cannot tell whether {host} is in your own network, because the network \
             interfaces cannot be read: {err}"
        )
    })?;
    let others = public.iter().filter(|ip| own_network(**ip, &own).is_none());
    let others: Vec<IpAddr> = others.copied().collect();
    match own_network(*first, &own) {
        Some(network) if others.is_empty() => {
            let address = match first.to_string() {
                ip if ip == host => ip,
                ip => format!("{host} ({ip})"),
            };
            Err(format!(
                "{address} is in {network}, so it is in your own network, and mise does not \
                 connect to it"
            ))
        }
        _ => Ok(others),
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
    fn evaluation_threads_send_without_a_runtime_of_their_own() {
        let mut transport = Transport::new(Mode::new(false, true));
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
    fn only_a_github_commit_without_a_hash_has_unchecked_contents() {
        let commit = |nar_hash| LockedFetch::GitHub {
            owner: "o".into(),
            repo: "r".into(),
            rev: "0".repeat(40),
            nar_hash,
        };
        let (url, hash) = ("https://example.com/a".to_string(), "sha256-x".to_string());
        assert!(contents(&commit(None)) == Contents::Unchecked);
        for checked in [
            commit(Some(hash.clone())),
            LockedFetch::git(&url, "0".repeat(40)).with_submodules(true),
            LockedFetch::Url {
                url: url.clone(),
                sha256: hash.clone(),
            },
            LockedFetch::File {
                url: url.clone(),
                nar_hash: hash.clone(),
            },
            LockedFetch::Tarball {
                url,
                nar_hash: hash,
            },
        ] {
            assert!(contents(&checked) == Contents::Checked, "{checked}");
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
        let check =
            |url: &str| check_destination(&reqwest::Url::parse(url).unwrap(), Network::default());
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

    fn ips(ips: &[&str]) -> Vec<IpAddr> {
        ips.iter().map(|ip| ip.parse().unwrap()).collect()
    }

    fn network(ip: &str, mask: &str) -> OwnNetwork {
        OwnNetwork::new("eth0", ip.parse().unwrap(), Some(mask.parse().unwrap())).unwrap()
    }

    #[test]
    fn only_the_public_addresses_of_a_name_are_used() {
        let find = |found: &[&str]| reachable("h.example", ips(found).into_iter(), Ok(vec![]));
        for (found, used) in [
            (&["10.0.0.1", "8.8.8.8"][..], &["8.8.8.8"][..]),
            (&["8.8.8.8", "127.0.0.1", "::1"], &["8.8.8.8"]),
            (
                &[
                    "::ffff:192.168.0.1",
                    "2606:4700::1111",
                    "fd00::1",
                    "1.1.1.1",
                ],
                &["2606:4700::1111", "1.1.1.1"],
            ),
        ] {
            assert_eq!(find(found).unwrap(), ips(used), "{found:?}");
        }
        for found in [&["10.0.0.1", "::1"][..], &["::ffff:127.0.0.1"], &[]] {
            let err = find(found).unwrap_err();
            assert_eq!(err, "h.example has no public network address");
        }
    }

    #[test]
    fn an_address_in_the_users_own_network_is_not_used() {
        let own = vec![
            network("93.184.216.20", "255.255.255.0"),
            network("2a02:1234:5678:1::5", "ffff:ffff:ffff:ffff::"),
            // Only the address itself.
            network("9.9.9.9", "0.0.0.0"),
            network("1.0.0.1", "255.255.255.255"),
            network("2606:4700::1", "::"),
        ];
        let find = |found: &[&str]| reachable("h.example", ips(found).into_iter(), Ok(own.clone()));
        for ip in [
            "93.184.216.20",
            "93.184.216.255",
            "2a02:1234:5678:1::10",
            "9.9.9.9",
            "1.0.0.1",
            "2606:4700::1",
            // Other spellings of 93.184.216.34.
            "::ffff:93.184.216.34",
            "64:ff9b::5db8:d822",
            "2002:5db8:d822::1",
        ] {
            let err = find(&[ip]).unwrap_err();
            assert!(err.contains("is in your own network"), "{err}");
            assert_eq!(find(&[ip, "1.1.1.1"]).unwrap(), ips(&["1.1.1.1"]), "{ip}");
        }
        for ip in [
            "93.184.217.1",
            "2a02:1234:5678:2::10",
            "8.8.8.8",
            "9.9.9.8",
            "2606:4700::2",
        ] {
            assert_eq!(find(&[ip]).unwrap(), ips(&[ip]));
        }
    }

    #[test]
    fn the_error_names_the_address_and_its_network() {
        let own = || {
            Ok(vec![
                network("93.184.216.20", "255.0.0.0"),
                network("2a02:1234:5678:1::5", "ffff:ffff:ffff:ffff::"),
                network("1.0.0.1", "0.0.0.0"),
            ])
        };
        let fail = |host: &str, ip| reachable(host, ips(&[ip]).into_iter(), own()).unwrap_err();
        let end = "so it is in your own network, and mise does not connect to it";
        assert_eq!(
            fail("h.example", "93.184.216.34"),
            format!("h.example (93.184.216.34) is in 93.0.0.0/8 of network interface eth0, {end}")
        );
        let ip = "2a02:1234:5678:1::10";
        assert_eq!(
            fail(ip, ip),
            format!("{ip} is in 2a02:1234:5678:1::/64 of network interface eth0, {end}")
        );
        let err = fail("1.0.0.1", "1.0.0.1");
        assert!(err.starts_with("1.0.0.1 is in 1.0.0.1/32 of"), "{err}");
    }

    /// A network where every name has the address 93.184.216.34, and so has this
    /// computer's network.
    fn at_home() -> Network {
        Network {
            lookup: |_| Box::pin(async { Ok(vec!["93.184.216.34:0".parse().unwrap()]) }),
            own: || Ok(vec![network("93.184.216.20", "255.255.255.0")]),
        }
    }

    /// Send a request for `url`, which must fail, and return the text with its causes.
    async fn refused(mut clients: Clients, url: &'static str) -> String {
        tokio::task::spawn_blocking(move || {
            let mode = Mode::new(false, true);
            match send(&mut clients, mode, url, &[], None, Answer::default()) {
                Ok(_) => panic!("{url} was sent"),
                Err(err) => with_causes(err).to_string(),
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn requests_do_not_go_to_the_users_own_network() {
        for (url, address) in [
            ("https://nas.example/a", "nas.example (93.184.216.34)"),
            ("https://93.184.216.34/a", "93.184.216.34"),
        ] {
            let clients = Clients {
                network: at_home(),
                ..Clients::default()
            };
            let err = refused(clients, url).await;
            let expected = format!("{address} is in 93.184.216.0/24 of network interface eth0");
            assert!(err.contains(&expected), "{err}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_redirect_does_not_lead_to_the_users_own_network() {
        for (to, address) in [
            ("https://nas.example/a", "nas.example (93.184.216.34)"),
            ("https://93.184.216.34/a", "93.184.216.34"),
        ] {
            // Stands in for start.example, and carries nothing else.
            let (port, root) = redirecting_proxy("start.example", to);
            let proxy = format!("http://127.0.0.1:{port}");
            let routes = Matcher::builder()
                .all(proxy.as_str())
                .no("nas.example,93.184.216.34")
                .build();
            let mut clients = Clients {
                network: at_home(),
                ..Clients::default()
            };
            let start = "https://start.example/a";
            let through = route(&routes, &reqwest::Url::parse(start).unwrap());
            let trusting = install::client_builder()
                .tls_certs_merge([root])
                .proxy(reqwest::Proxy::all(proxy).unwrap());
            let key = route_key(through.as_ref());
            clients.built.insert(key, trusting.build().unwrap());
            clients.routes = Some(routes);
            let err = refused(clients, start).await;
            let expected = format!("{address} is in 93.184.216.0/24 of network interface eth0");
            assert!(err.contains(&expected), "{err}");
        }
    }

    /// An HTTP proxy that answers one request for `host` itself, with a redirect.
    /// Returns its port and the certificate of the host.
    fn redirecting_proxy(host: &str, to: &str) -> (u16, reqwest::Certificate) {
        use std::io::Write;
        fn read_head(stream: &mut impl Read) {
            let (mut head, mut byte) = (Vec::new(), [0]);
            while !head.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                head.extend(byte);
            }
        }
        let certified = rcgen::generate_simple_self_signed([host.to_owned()]).unwrap();
        let root = reqwest::Certificate::from_der(certified.cert.der()).unwrap();
        let key = rustls::pki_types::PrivateKeyDer::try_from(certified.signing_key.serialize_der());
        let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certified.cert.der().clone()], key.unwrap())
            .unwrap();
        let answer = format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_head(&mut stream);
            stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
            let session = rustls::ServerConnection::new(config.into()).unwrap();
            let mut tls = rustls::StreamOwned::new(session, stream);
            read_head(&mut tls);
            let _ = tls.write_all(answer.as_bytes()).and_then(|()| tls.flush());
        });
        (port, root)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_proxy_keeps_the_scope_of_its_address() {
        use reqwest::dns::Resolve;
        let address = std::net::SocketAddrV6::new("fe80::1".parse().unwrap(), 0, 0, 7);
        let mut network = at_home();
        network.lookup = |_| {
            let address = std::net::SocketAddrV6::new("fe80::1".parse().unwrap(), 0, 0, 7);
            Box::pin(async move { Ok(vec![address.into()]) })
        };
        let resolver = PublicOnly {
            proxy: Some("proxy.example".to_owned()),
            network,
        };
        let found = resolver.resolve("proxy.example".parse().unwrap()).await;
        let found: Vec<SocketAddr> = found.unwrap_or_else(|err| panic!("{err}")).collect();
        assert_eq!(found, [SocketAddr::V6(address)]);
        // Any other name gets no such address.
        let other = resolver.resolve("other.example".parse().unwrap()).await;
        assert!(other.is_err());
    }

    #[test]
    fn a_point_to_point_connection_is_the_users_own_network() {
        for (ip, peer, mask, own, others) in [
            // WireGuard: Linux gives the address itself as the peer, or none.
            (
                "93.184.216.2",
                Some("93.184.216.2"),
                "255.255.255.0",
                &["93.184.216.2", "93.184.216.1", "93.184.216.255"][..],
                &["93.184.217.1"][..],
            ),
            (
                "2a02:1234:5678:1::2",
                None,
                "ffff:ffff:ffff:ffff::",
                &["2a02:1234:5678:1::2", "2a02:1234:5678:1::1"],
                &["2a02:1234:5678:2::1"],
            ),
            // A tunnel to one other computer.
            (
                "93.184.216.2",
                Some("8.8.4.4"),
                "255.255.255.255",
                &["93.184.216.2", "8.8.4.4"],
                &["93.184.216.1", "8.8.4.5"],
            ),
            // The range is the peer's.
            (
                "93.184.216.2",
                Some("8.8.4.4"),
                "255.255.255.0",
                &["93.184.216.2", "8.8.4.4", "8.8.4.5"],
                &["8.8.8.8"],
            ),
            (
                "93.184.216.2",
                Some("8.8.4.4"),
                "0.0.0.0",
                &["93.184.216.2", "8.8.4.4"],
                &["93.184.216.1", "8.8.4.5", "1.1.1.1"],
            ),
            (
                "2606:4700::1",
                None,
                "::",
                &["2606:4700::1"],
                &["2606:4700::2"],
            ),
        ] {
            let peer = peer.map(|peer| peer.parse().unwrap());
            let mask = Some(mask.parse().unwrap());
            let networks = OwnNetwork::of("wg0", ip.parse().unwrap(), peer, mask).unwrap();
            for ip in ips(own) {
                assert!(own_network(ip, &networks).is_some(), "{ip} in {networks:?}");
            }
            for ip in ips(others) {
                assert!(
                    own_network(ip, &networks).is_none(),
                    "{ip} not in {networks:?}"
                );
            }
        }
    }

    #[test]
    fn unreadable_interfaces_allow_nothing() {
        let own = Err(io::Error::other("denied"));
        let err = reachable("h.example", ips(&["1.1.1.1"]).into_iter(), own).unwrap_err();
        assert!(err.contains("cannot be read: denied"), "{err}");
        let ip = "1.1.1.1".parse().unwrap();
        assert!(OwnNetwork::new("eth0", ip, None).is_err());
        assert!(OwnNetwork::new("eth0", ip, Some("ffff::".parse().unwrap())).is_err());
    }

    #[test]
    fn the_interfaces_of_this_computer_are_read() {
        let own = own_networks().unwrap();
        let network = own_network("127.0.0.1".parse().unwrap(), &own);
        let text = network.map(ToString::to_string).unwrap_or_default();
        assert!(
            text.starts_with("127.0.0.0/8 of network interface lo"),
            "{own:?}"
        );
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
        check_target(&target, Some(&route), Network::default()).unwrap();
        let sent = guarded(Some(&route), Network::default())
            .unwrap()
            .get(target)
            .send()
            .await;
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
        check_target(&target, None, Network::default()).unwrap();
        let err = guarded(None, Network::default())
            .unwrap()
            .get(target)
            .send()
            .await
            .unwrap_err();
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
            let err = check_target(&target, Some(&route), Network::default()).unwrap_err();
            assert!(err.contains("configured proxy"), "{err}");
        }
        let other = reqwest::Url::parse("https://example.com/x").unwrap();
        check_target(&other, Some(&route), Network::default()).unwrap();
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
        // Without local builds, a request needs to be known as a checked one.
        let err = send_in(
            Mode::new(false, false),
            "https://example.com/a.tar.gz",
            &[],
            None,
        );
        assert!(err.contains("without a content hash"), "{err}");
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
