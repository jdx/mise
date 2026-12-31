//! Only failures obtaining the channel pointer can be an outage. After
//! receiving it, every snapshot, manifest and shard is mandatory.
use super::{INDEX, KEY, LOCK, MARKER, install::HttpStatus, missing};
use jdx_err::{Result, ensure};
use reqwest::StatusCode;
use sha2::{Digest, Sha256};
use std::error::Error;
use std::io::{self, Read};
use std::path::Path;

#[derive(Debug, thiserror::Error)]
#[error("hosted Nix index unavailable")]
pub(in crate::backend::nix_backend) struct Unavailable;

// Check before initializing anything, including the marker. A dangling
// link, orphaned lock or interrupted bootstrap is not a clean first use.
pub(super) fn first_use(state: &Path) -> Result<bool> {
    ensure!(
        state.is_absolute(),
        "expected an absolute mise state directory"
    );
    for parent in state.ancestors() {
        if !missing(parent)? {
            // open() follows links in parent components, but opens the state
            // directory itself with O_NOFOLLOW. Check the same directory here.
            let meta = if parent == state {
                parent.symlink_metadata()?
            } else {
                parent.metadata()?
            };
            super::check_state(parent, &meta)?;
            break;
        }
    }
    Ok(
        missing(&state.join(INDEX))?
            && missing(&state.join(MARKER))?
            && missing(&state.join(LOCK))?,
    )
}

/// Whether a request got no answer, or only that the server is not available.
pub(in crate::backend::nix_backend) fn is_outage(error: &io::Error) -> bool {
    let Some(cause) = error.get_ref() else {
        return false;
    };
    if let Some(status) = cause.downcast_ref::<HttpStatus>() {
        return matches!(
            status.0,
            StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT
        );
    }
    let Some(request) = cause.downcast_ref::<reqwest::Error>() else {
        return false;
    };
    if request.is_timeout() || request.is_dns() {
        return true;
    }
    // A TLS failure is also a connect error. Require an actual socket
    // refusal or reachability error, never just is_connect() or a string.
    if request.is_connect() {
        let mut next = request.source();
        while let Some(source) = next {
            if let Some(socket) = source.downcast_ref::<io::Error>() {
                return matches!(
                    socket.kind(),
                    io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::NetworkUnreachable
                        | io::ErrorKind::HostUnreachable
                        | io::ErrorKind::TimedOut
                );
            }
            next = source.source();
        }
    }
    false
}

/// Why the request behind `error` failed: the last of its causes.
pub(in crate::backend::nix_backend) fn root_cause(error: &reqwest::Error) -> String {
    let causes = std::iter::successors(error.source(), |e| (*e).source());
    let reason = causes.last().map_or(error.to_string(), ToString::to_string);
    if reason == "tunnel error: unsuccessful" {
        // Any answer but 200 and 407.
        return "the proxy did not connect to it".into();
    }
    reason
}

/// The host that could not be reached, and why, if that is what `error` says.
pub(super) fn unreached(error: &io::Error) -> Option<(String, String)> {
    let cause = error.get_ref()?;
    if let Some(inner) = cause.downcast_ref::<io::Error>() {
        return unreached(inner);
    }
    let request = cause.downcast_ref::<reqwest::Error>()?;
    if !(request.is_connect() || request.is_dns()) || !got_no_answer(error) {
        return None;
    }
    let host = request.url()?.host_str()?.to_owned();
    Some((host, root_cause(request)))
}

/// Whether asking a server came to nothing: it could not be reached, the connection ended
/// before the answer, no more of it came in time, or the server says that it can't answer
/// now. A wrong certificate, a refused login and an answer that ends early are none of these.
/// [is_outage] is narrower, as it lets mise choose another source.
pub(in crate::backend::nix_backend) fn got_no_answer(error: &io::Error) -> bool {
    let Some(cause) = error.get_ref() else {
        return false;
    };
    if let Some(status) = cause.downcast_ref::<HttpStatus>() {
        return matches!(status.0.as_u16(), 408 | 429 | 500..=599);
    }
    if let Some(inner) = cause.downcast_ref::<io::Error>() {
        return got_no_answer(inner);
    }
    let Some(request) = cause.downcast_ref::<reqwest::Error>() else {
        return false;
    };
    if request.is_timeout() || request.is_dns() {
        return true;
    }
    // The answer began.
    if !request.is_connect() && !request.is_request() {
        return false;
    }
    let mut next = request.source();
    while let Some(source) = next {
        if let Some(socket) = source.downcast_ref::<io::Error>() {
            use io::ErrorKind::*;
            // A TLS error is an InvalidData or Other. OpenSSL also has its own type for a
            // connection that ends within the handshake, so that counts as one, too.
            if matches!(
                socket.kind(),
                ConnectionRefused
                    | ConnectionReset
                    | ConnectionAborted
                    | NotConnected
                    | BrokenPipe
                    | HostUnreachable
                    | NetworkUnreachable
                    | NetworkDown
                    | TimedOut
                    | UnexpectedEof
            ) {
                return true;
            }
        }
        // Types that reqwest doesn't expose, so only their messages tell them apart. The
        // proxy was asked and did not connect, or the server closed the connection. Neither
        // says anything about the package. If the proxy could not be asked, the tunnel error
        // has a cause, which decides: a socket error, or a wrong certificate of the proxy.
        let said = source.to_string();
        if (said.starts_with("tunnel error: ") && source.source().is_none())
            || said == "connection closed before message completed"
        {
            return true;
        }
        next = source.source();
    }
    false
}

// Prefetch before first bootstrap. A failed connection must not strand an
// empty checkpoint that looks like damaged state on the next lookup.
// Client::refresh still validates this exact pointer against the live floor.
pub(super) fn pointer(
    fetch: impl FnOnce(&str) -> io::Result<Box<dyn Read>>,
) -> Result<(String, Vec<u8>)> {
    let id = hex::encode(Sha256::digest(hex::decode(KEY)?));
    let key = format!("v1/{id}/stable.json");
    let mut bytes = Vec::new();
    let result = fetch(&key).and_then(|reader| reader.take(257).read_to_end(&mut bytes));
    match result {
        Err(error) if bytes.is_empty() && is_outage(&error) => {
            Err(jdx_err::Report::new(error).wrap_err(Unavailable))
        }
        Err(error) => Err(error.into()),
        Ok(_) => Ok((key, bytes)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn existing_or_untrusted_state_is_never_clean() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        assert!(first_use(&state)?);
        fs::create_dir(&state)?;
        fs::set_permissions(&state, fs::Permissions::from_mode(0o777))?;
        assert!(first_use(&state).is_err());
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
        for path in [MARKER, INDEX, LOCK] {
            symlink("missing", state.join(path))?;
            assert!(!first_use(&state)?);
            fs::remove_file(state.join(path))?;
        }
        Ok(())
    }

    #[test]
    fn only_trusted_parent_links_allow_first_use() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let parent = tmp.path().join("real");
        let link = tmp.path().join("link");
        let state = link.join("missing/state");
        symlink(&parent, &link)?;
        assert!(first_use(&state).is_err());
        fs::create_dir(&parent)?;
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700))?;
        assert!(first_use(&state)?);
        assert!(!parent.join("missing").exists());
        assert!(first_use(&link).is_err());
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o777))?;
        assert!(first_use(&state).is_err());
        Ok(())
    }

    #[test]
    fn rejects_redirects_missing_objects_and_malformed_pointers() -> Result<()> {
        for status in [301, 302, 403, 404, 429, 500, 502, 503, 504] {
            let error = pointer(|_| {
                Err(io::Error::other(HttpStatus(
                    StatusCode::from_u16(status).unwrap(),
                )))
            })
            .unwrap_err();
            assert_eq!(error.is::<Unavailable>(), matches!(status, 502..=504));
        }
        let (_, bytes) = pointer(|key| {
            assert_eq!(
                key,
                "v1/a55dc89a3f9014a8c32357f7850cee8485690f535fe73db71e2ca09ad20b8d48/stable.json"
            );
            Ok(Box::new(io::repeat(b'x')))
        })?;
        assert_eq!(bytes.len(), 257);
        assert!(jdix_index::feed::Checkpoint::from_pointer(&bytes).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn a_resolver_failure_is_an_outage_only_at_the_pointer() -> Result<()> {
        struct Unresolved;
        impl reqwest::dns::Resolve for Unresolved {
            fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
                Box::pin(async { Err(io::Error::from(io::ErrorKind::Other).into()) })
            }
        }

        let http = reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(Unresolved)
            .build()?;
        let failure = || async {
            let error = http
                .get("https://catalog.invalid/")
                .send()
                .await
                .unwrap_err();
            assert!(error.is_dns());
            io::Error::other(error)
        };
        let error = failure().await;
        let outage = pointer(|_| Err(error)).unwrap_err();
        assert!(outage.is::<Unavailable>());
        let later = super::super::lookup_error("jq", "x86_64-linux", failure().await.into());
        assert!(!later.is::<Unavailable>() && !later.is::<super::super::Absent>());
        Ok(())
    }

    #[tokio::test]
    async fn only_a_transport_timeout_is_an_outage() -> Result<()> {
        // Let the local socket accept the connection but never send headers.
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_millis(100))
            .build()?;
        let error = http
            .get(format!("http://{}/", listener.local_addr()?))
            .send()
            .await
            .unwrap_err();
        assert!(error.is_timeout());
        let outage = pointer(|_| Err(io::Error::other(error))).unwrap_err();
        assert!(outage.is::<Unavailable>());
        for kind in [
            io::ErrorKind::TimedOut,
            io::ErrorKind::NotFound,
            io::ErrorKind::InvalidData,
        ] {
            assert!(
                !pointer(|_| Err(kind.into()))
                    .unwrap_err()
                    .is::<Unavailable>()
            );
        }
        Ok(())
    }

    /// Read a request, and answer it with `text`.
    fn send(mut stream: impl Read + io::Write, text: &str) {
        // A close without reading all of it would be a reset.
        let _ = stream.read(&mut [0; 4096]);
        let _ = stream.write_all(text.as_bytes());
    }

    /// The address of a server on this machine that does `serve` with each connection.
    fn server(serve: impl Fn(TcpStream) + Send + 'static) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                serve(stream.unwrap());
            }
        });
        address
    }

    /// The error of asking `url` through `proxy`, as mise asks for Nix files.
    async fn asking(url: &str, proxy: Option<&str>, timeout: Duration) -> io::Error {
        let http = mise_tls::build_client(|| {
            let http = reqwest::Client::builder().no_proxy().timeout(timeout);
            match proxy {
                Some(proxy) => http.proxy(reqwest::Proxy::all(proxy).unwrap()),
                None => http,
            }
        })
        .unwrap();
        io::Error::other(match http.get(url).send().await {
            Ok(answer) => answer.bytes().await.unwrap_err(),
            Err(error) => error,
        })
    }

    /// For what must not depend on how fast this machine is.
    const LONG: Duration = Duration::from_secs(30);
    const BEGUN: &str = "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nhalf";

    #[tokio::test]
    async fn a_server_that_waits_too_long_gave_no_answer() {
        for begun in ["", BEGUN] {
            let waits = server(move |mut stream| {
                send(&mut stream, begun);
                std::thread::sleep(LONG);
            });
            let error = asking(
                &format!("http://{waits}/"),
                None,
                Duration::from_millis(100),
            )
            .await;
            assert!(got_no_answer(&error), "{error:?}");
        }
    }

    #[tokio::test]
    async fn only_a_connection_without_an_answer_got_none() {
        let closed = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .unwrap();
        let closes = server(|stream| send(stream, ""));
        for address in [closed, closes] {
            let error = asking(&format!("http://{address}/"), None, LONG).await;
            assert!(got_no_answer(&error), "{error:?}");
        }
        let half = server(|stream| send(stream, BEGUN));
        let other = server(|stream| send(stream, "neither HTTP nor TLS\r\n\r\n"));
        for url in [
            format!("http://{half}/"),
            format!("http://{other}/"),
            format!("https://{other}/"),
        ] {
            let error = asking(&url, None, LONG).await;
            assert!(!got_no_answer(&error), "{error:?}");
        }
    }

    #[tokio::test]
    async fn a_proxy_that_does_not_connect_is_no_answer_but_a_wrong_certificate_is_an_error() {
        let key = rcgen::generate_simple_self_signed(["127.0.0.1".to_owned()]).unwrap();
        let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![key.cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.signing_key.serialize_der()).into(),
        )
        .unwrap();
        let tls = Arc::new(tls);
        let unknown = server(move |stream| {
            let connection = rustls::ServerConnection::new(tls.clone()).unwrap();
            send(
                rustls::StreamOwned::new(connection, stream),
                "HTTP/1.1 502 Bad Gateway\r\n\r\n",
            );
        });
        let closed = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .unwrap();
        let closes = server(|stream| send(stream, ""));
        let busy = server(|stream| send(stream, "HTTP/1.1 502 Bad Gateway\r\n\r\n"));
        let login = server(|stream| {
            send(stream, "HTTP/1.1 407 Proxy Authentication Required\r\n\r\n");
        });
        for (proxy, no_answer) in [
            (format!("http://{closed}"), true),
            (format!("https://{closed}"), true),
            (format!("http://{closes}"), true),
            (format!("http://{busy}"), true),
            (format!("http://{login}"), true),
            // It has no TLS, or a certificate that nobody vouches for.
            (format!("https://{busy}"), false),
            (format!("https://{unknown}"), false),
        ] {
            let error = asking("https://cache.invalid/", Some(&proxy), LONG).await;
            assert_eq!(got_no_answer(&error), no_answer, "{proxy}: {error:?}");
        }
        let error = asking(&format!("https://{unknown}/"), None, LONG).await;
        assert!(!got_no_answer(&error), "{error:?}");
    }

    #[tokio::test]
    async fn a_proxy_whose_name_is_not_found_gave_no_answer() {
        struct Unresolved;
        impl reqwest::dns::Resolve for Unresolved {
            fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
                Box::pin(async { Err(io::Error::from(io::ErrorKind::Other).into()) })
            }
        }
        let http = reqwest::Client::builder()
            .no_proxy()
            .proxy(reqwest::Proxy::all("http://proxy.invalid").unwrap())
            .dns_resolver(Unresolved)
            .build()
            .unwrap();
        let error = http.get("https://cache.invalid/").send().await.unwrap_err();
        assert!(got_no_answer(&io::Error::other(error)));
    }

    #[test]
    fn a_busy_server_gave_no_answer_and_a_refusal_is_one() {
        for code in 300..600 {
            let status = HttpStatus(StatusCode::from_u16(code).unwrap());
            let expected = matches!(code, 408 | 429 | 500..);
            assert_eq!(got_no_answer(&io::Error::other(status)), expected, "{code}");
        }
        // Without a request, such an error is about something on this machine.
        for kind in [io::ErrorKind::TimedOut, io::ErrorKind::NotFound] {
            assert!(!got_no_answer(&kind.into()));
        }
    }
}
