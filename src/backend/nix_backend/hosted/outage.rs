//! Only failures obtaining the channel pointer can be an outage. After
//! receiving it, every snapshot, manifest and shard is mandatory.
use super::{INDEX, KEY, LOCK, MARKER, install::HttpStatus, missing};
use eyre::{Result, ensure};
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
            ensure!(
                meta.is_dir() && crate::config::config_file::metadata_owned_by_user(&meta),
                "expected a trusted mise state directory at {}",
                parent.display()
            );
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
            Err(eyre::Report::new(error).wrap_err(Unavailable))
        }
        Err(error) => Err(error.into()),
        Ok(_) => Ok((key, bytes)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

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
}
