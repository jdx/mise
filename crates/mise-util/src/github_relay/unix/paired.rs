//! A single already-paired stream in place of the SSH socket forward.
//! Only the git smart HTTP endpoints are reachable over this transport.
use super::*;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::{convert::Infallible, process::Stdio};
use tokio::io::{AsyncRead, AsyncWrite};

/// Serve only the repository approved on this machine. Never accept a scope
/// or a destination URL from the stream.
pub async fn serve_git(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    repo: &str,
) -> Result<()> {
    let scope = Scope::from_flags(true, &[repository(repo)?], false)?.expect("enabled");
    let broker = Broker::new(scope, "bootstrap setup")?;
    serve(stream, broker).await
}

async fn serve(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    broker: Broker,
) -> Result<()> {
    let cancel = broker.cancel.clone().drop_guard();
    let service = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
        let broker = broker.clone();
        async move {
            let response = if req.uri().path().starts_with("/git/") {
                handle(State(broker), req.map(Body::new)).await
            } else {
                Response::builder()
                    .status(403)
                    .body(Body::empty())
                    .expect("valid response")
            };
            Ok::<_, Infallible>(response)
        }
    });
    hyper::server::conn::http2::Builder::new(TokioExecutor::new())
        .max_concurrent_streams(8)
        .serve_connection(TokioIo::new(stream), service)
        .await?;
    drop(cancel);
    Ok(())
}

/// The local adapter has checked the capability. Keep the capability,
/// local headers and any Git credentials off the paired connection.
pub(super) async fn forward(
    mut sender: hyper::client::conn::http2::SendRequest<Body>,
    request: Request,
    url: String,
    _permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<Response> {
    let (parts, body) = request.into_parts();
    let mut req = hyper::Request::builder().method(parts.method).uri(url);
    for name in ["accept", "content-type", "git-protocol", "content-encoding"] {
        if let Some(value) = parts.headers.get(name) {
            req = req.header(name, value);
        }
    }
    sender.ready().await?;
    let response = sender.send_request(req.body(body)?).await?;
    let mut builder = Response::builder().status(response.status());
    for name in ["content-type", "content-length"] {
        if let Some(value) = response.headers().get(name) {
            builder = builder.header(name, value);
        }
    }
    Ok(builder.body(Body::new(response.into_body()))?)
}

fn isolated_git(dir: &Path) -> tokio::process::Command {
    let mut git = tokio::process::Command::new("git");
    git.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ALLOW_PROTOCOL", "http")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir(dir)
        .args(["-c", "http.followRedirects=false"])
        .kill_on_drop(true);
    git
}

async fn prepare_clone(
    url: &str,
    checkout: &Path,
    git_ref: Option<&str>,
) -> Result<tokio::process::Command> {
    let parent = checkout
        .parent()
        .ok_or_else(|| jdx_err::err!("missing checkout parent"))?;
    let mut git = isolated_git(parent);
    // clone --branch accepts short names and prefers a branch over a tag
    // with the same name. Fetch a fully qualified ref by its exact name
    // into an empty repository, preserving it for the reviewed checkout.
    if let Some(reference) = git_ref.filter(|name| name.starts_with("refs/")) {
        if !isolated_git(parent)
            .args(["check-ref-format", reference])
            .status()
            .await?
            .success()
        {
            bail!("invalid full Git ref");
        }
        tokio::fs::create_dir(checkout).await?;
        for args in [
            &["init", "--quiet", "--template="][..],
            &["config", "core.hooksPath", "/dev/null"],
            &["remote", "add", "origin", "--", url],
        ] {
            if !isolated_git(checkout).args(args).status().await?.success() {
                bail!("could not initialize paired checkout");
            }
        }
        // The later checkout sets up tracking from the remote-tracking
        // branch. Keep tags and other exact refs under their original names.
        let destination = reference
            .strip_prefix("refs/heads/")
            .map(|branch| format!("refs/remotes/origin/{branch}"))
            .unwrap_or_else(|| reference.to_owned());
        git.current_dir(checkout).args([
            "fetch",
            "--depth=1",
            "--no-tags",
            "--no-recurse-submodules",
            "--",
            "origin",
            &format!("{reference}:{destination}"),
        ]);
    } else {
        git.args([
            "clone",
            "--depth=1",
            "--no-checkout",
            "--template=",
            "--config",
            "core.hooksPath=/dev/null",
        ]);
        if let Some(reference) = git_ref {
            git.args(["--branch", reference]);
        }
        git.args(["--", url]).arg(checkout);
    }
    Ok(git)
}

/// No checkout, hooks, global Git configuration, local credential helper,
/// submodule fetches or transfer of the capability into the stored origin.
pub async fn clone_git(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    repo: &str,
    checkout: &Path,
    git_ref: Option<&str>,
) -> Result<()> {
    let url = format!("https://github.com/{}.git", repository(repo)?);
    let (sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream)).await?;
    let git = prepare_clone(&url, checkout, git_ref).await?;
    tokio::pin!(connection);
    tokio::select! {
        result = &mut connection => {
            result?;
            bail!("GitHub relay disconnected before the clone finished")
        }
        status = run_adapter(git, None, Transport::Paired(sender)) => {
            // Let the adapter release its last sender and drive HTTP/2's
            // graceful shutdown before the caller closes the QUIC endpoint.
            // Once Git has exited the peer cannot hold up bootstrap.
            let _ = tokio::time::timeout(Duration::from_secs(3), connection).await;
            if !status?.success() {
                bail!("could not clone {url} through the paired GitHub relay");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn full_ref_chooses_between_branch_and_tag() -> Result<()> {
        let source = tempfile::tempdir()?;
        for args in [
            &["init", "--quiet", "--template=", "--initial-branch=live"][..],
            &["config", "user.email", "test@example.invalid"],
            &["config", "user.name", "Test"],
            &["commit", "--allow-empty", "-m", "tag"],
            &["tag", "live"],
            &["commit", "--allow-empty", "-m", "branch"],
        ] {
            assert!(
                isolated_git(source.path())
                    .args(args)
                    .status()
                    .await?
                    .success()
            );
        }
        let url = source.path().to_str().unwrap();
        for (reference, expected) in [("refs/tags/live", "tag"), ("refs/heads/live", "branch")] {
            let checkout = source.path().join(expected);
            let mut git = prepare_clone(url, &checkout, Some(reference)).await?;
            assert!(
                git.env("GIT_ALLOW_PROTOCOL", "file")
                    .status()
                    .await?
                    .success()
            );
            if expected == "branch" {
                assert!(
                    isolated_git(&checkout)
                        .args([
                            "checkout",
                            "-B",
                            "live",
                            "--track",
                            "refs/remotes/origin/live"
                        ])
                        .status()
                        .await?
                        .success()
                );
                let upstream = isolated_git(&checkout)
                    .args(["for-each-ref", "--format=%(upstream)", "refs/heads/live"])
                    .stdout(Stdio::piped())
                    .output()
                    .await?;
                assert_eq!(
                    String::from_utf8(upstream.stdout)?.trim(),
                    "refs/remotes/origin/live"
                );
            }
            let output = isolated_git(&checkout)
                .args(["log", "-1", "--format=%s", reference])
                .stdout(Stdio::piped())
                .output()
                .await?;
            assert_eq!(String::from_utf8(output.stdout)?.trim(), expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn only_git_reads_for_the_approved_repository() -> Result<()> {
        let mut upstream = mockito::Server::new_async().await;
        let pack = upstream
            .mock("POST", "/example/project.git/git-upload-pack")
            .match_header("authorization", "Basic eC1hY2Nlc3MtdG9rZW46dGVzdA==")
            .with_header("authorization", "must not cross the channel")
            .with_body("pack")
            .create_async()
            .await;
        let broker = Broker {
            scope: Scope::from_flags(true, &["example/project".into()], false)?.unwrap(),
            audit: Arc::new(Audit::new("test", Options::default())),
            client: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            permits: Arc::new(Semaphore::new(8)),
            cancel: CancellationToken::new(),
            token: Arc::new("test".into()),
            test_upstream: Some(upstream.url()),
        };
        let (a, b) = tokio::io::duplex(16384);
        let server = tokio::spawn(serve(a, broker));
        let (mut sender, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(b)).await?;
        let client = tokio::spawn(connection);
        for (method, path, status) in [
            ("POST", "git/example/project.git/git-upload-pack", 200),
            ("POST", "git/example/other.git/git-upload-pack", 403),
            ("POST", "git/example/project.git/git-receive-pack", 403),
            ("GET", "api/repos/example/project/releases", 403),
        ] {
            let request = hyper::Request::builder()
                .method(method)
                .uri(format!("http://localhost/{path}"))
                .body(Body::empty())?;
            let response = sender.send_request(request).await?;
            assert_eq!(response.status(), status);
            assert!(!response.headers().contains_key("authorization"));
        }
        pack.assert_async().await;
        drop(sender);
        client.await??;
        server.await??;
        Ok(())
    }
}
