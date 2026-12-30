use super::*;

#[tokio::test(flavor = "multi_thread")]
async fn test_github_oauth_401_refreshes_and_retries_once() {
    let (port, count, requests) = spawn_recording_server(vec![
        unauthorized_response(),
        github_oauth_token_response(),
        json_empty_array_response(),
    ])
    .await;
    let server_url = format!("http://127.0.0.1:{port}");
    let dir = tempfile::tempdir().unwrap();
    let cache_path = dir.path().join("github-oauth-tokens.toml");
    let _guard = set_test_github_oauth(&server_url, cache_path.clone());
    seed_github_oauth_cache(&cache_path);

    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer ghu-stale"));
    let client = Client::new(Duration::from_secs(3), ClientKind::Http).unwrap();
    let text = client
        .get_text_request(format!("{server_url}/api/v3/repos/owner/repo/releases"))
        .headers(&headers)
        .send()
        .await
        .unwrap_or_else(|err| {
            let requests = requests.lock().unwrap();
            panic!(
                "request failed: {err:#}\nrequests:\n{}",
                requests.join("\n---\n")
            );
        });

    assert_eq!(text, "[]");
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 3);
    let requests = requests.lock().unwrap();
    let first_request = requests[0].to_ascii_lowercase();
    let refresh_request = requests[1].to_ascii_lowercase();
    let retry_request = requests[2].to_ascii_lowercase();
    assert!(first_request.contains("get /api/v3/repos/owner/repo/releases"));
    assert!(first_request.contains("authorization: bearer ghu-stale"));
    assert!(refresh_request.contains("post /login/oauth/access_token"));
    assert!(retry_request.contains("get /api/v3/repos/owner/repo/releases"));
    assert!(retry_request.contains("authorization: bearer ghu-refreshed"));
    let cache = std::fs::read_to_string(cache_path).unwrap();
    assert!(cache.contains("ghu-refreshed"));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_github_oauth_401_reports_refreshed_token_source() {
    let (port, count, _requests) = spawn_recording_server(vec![
        unauthorized_response(),
        github_oauth_token_response(),
        unauthorized_response(),
    ])
    .await;
    let server_url = format!("http://127.0.0.1:{port}");
    let dir = tempfile::tempdir().unwrap();
    let cache_path = dir.path().join("github-oauth-tokens.toml");
    let _guard = set_test_github_oauth(&server_url, cache_path.clone());
    seed_github_oauth_cache(&cache_path);

    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer ghu-stale"));
    let client = Client::new(Duration::from_secs(3), ClientKind::Http).unwrap();
    let err = client
        .get_text_request(format!("{server_url}/api/v3/repos/owner/repo/releases"))
        .headers(&headers)
        .send()
        .await
        .unwrap_err();
    let msg = format!("{err:?}");

    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 3);
    assert!(
        msg.contains("github auth: yes (token from GitHub OAuth)"),
        "{msg}"
    );
    assert!(
        msg.contains("token from GitHub OAuth was rejected by GitHub"),
        "{msg}"
    );
}

/// Drive a real request through the client so the whole chain is covered:
/// the 403 handler calling `is_github_rate_limited`, the marker reaching
/// `is_transient`, and the retry loop acting on it. Asserting on the
/// request count is the point — passing the flag to
/// `github_forbidden_report` by hand would still pass if the call site
/// stopped supplying it. `/api/v3/` makes the loopback host a GitHub API
/// URL, the same trick the OAuth tests use.
async fn send_github_403(response: &'static str, retries: i64) -> (Report, usize) {
    let attempts = retries as usize + 1;
    let (port, count) = spawn_canned_server(vec![response; 8]).await;
    let _guard = set_test_http_retries(retries);
    let client = Client::new(Duration::from_secs(3), ClientKind::Http).unwrap();
    let err = client
        .get_text_request(format!(
            "http://127.0.0.1:{port}/api/v3/repos/aubepkg/aube/contents/x.json"
        ))
        .send()
        .await
        .expect_err("403 should be an error");
    let seen = count.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        seen <= attempts,
        "server saw {seen} requests, more than the {attempts} allowed"
    );
    (err, seen)
}

/// An exhausted primary limit must be retried. GitHub reports it as 403,
/// which `is_transient`'s status check treats as deterministic, so without
/// the marker a rate limit fails on the first attempt.
#[tokio::test(flavor = "current_thread")]
async fn test_github_rate_limited_403_is_retried() {
    let (err, seen) = send_github_403(github_rate_limited_response(), 3).await;

    assert_eq!(seen, 4, "exhausted limit should be retried: {err:?}");
    assert!(is_transient(&err), "{err:?}");
    // The marker must not change what the user reads. The auth line is not
    // asserted on here: `github_forbidden_report` covers it.
    let msg = format!("{err:?}");
    assert!(
        msg.contains("github rate limit: 0/5000 (core), resets at 1789456621"),
        "{msg}"
    );
    assert!(
        msg.contains("API rate limit exceeded for installation"),
        "{msg}"
    );
}

/// The secondary-limit branch: quota remains, but `retry-after` says to
/// back off. Covered separately so neither detector can regress alone.
#[tokio::test(flavor = "current_thread")]
async fn test_github_secondary_rate_limited_403_is_retried() {
    let (err, seen) = send_github_403(github_secondary_rate_limited_response(), 2).await;

    assert_eq!(seen, 3, "secondary limit should be retried: {err:?}");
    assert!(is_transient(&err), "{err:?}");
    assert!(
        format!("{err:?}").contains("secondary rate limit"),
        "{err:?}"
    );
}

/// A 403 with quota left and no `retry-after` is a refusal, not a rate
/// limit. It must stay deterministic so mise does not spend the whole
/// backoff on something that cannot succeed.
#[tokio::test(flavor = "current_thread")]
async fn test_github_forbidden_with_quota_left_is_not_retried() {
    let (err, seen) = send_github_403(github_forbidden_response(), 3).await;

    assert_eq!(seen, 1, "a refusal should not be retried: {err:?}");
    assert!(!is_transient(&err), "{err:?}");
}

/// A mirror that `url_replacements` names is not known to be GitHub's API, unless
/// it is under `/api/v3/`, so its 403 says nothing about a GitHub token, whatever headers it passes on.
#[tokio::test(flavor = "current_thread")]
async fn test_a_mirrors_403_is_not_a_github_refusal() {
    for response in [github_rate_limited_response(), github_forbidden_response()] {
        let (port, _count) = spawn_canned_server(vec![response]).await;
        let _guard = set_test_http_retries(0);
        let client = Client::new(Duration::from_secs(3), ClientKind::Http).unwrap();
        let err = client
            .get_text_request(format!("http://127.0.0.1:{port}/github/users/org/packages"))
            .send()
            .await
            .expect_err("403 should be an error");
        assert_eq!(error_code(&err), Some(403), "{err:?}");
        assert!(!is_github_refusal(&err), "{err:?}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn test_github_forbidden_report_includes_body_and_auth_state() {
    let (port, _count) = spawn_canned_server(vec![github_forbidden_response()]).await;
    let url = format!("http://127.0.0.1:{port}/repos/microsoft/edit/releases");
    let resp = reqwest::Client::new().get(url).send().await.unwrap();
    let rate_limit = github_rate_limit_summary(&resp);
    let status_error = resp
        .error_for_status_ref()
        .expect_err("403 response should be an error");
    let body = resp.text().await.unwrap();
    let err = github_forbidden_report(status_error, true, rate_limit, false, &body);
    let msg = format!("{err:?}");

    assert!(msg.contains("github auth: yes"));
    assert!(msg.contains("github rate limit: 42/5000 (core), resets at 1781337353"));
    assert!(msg.contains(r#"{"message":"secondary rate limit","docs":"url"}"#));
    // A secondary limit, without the header that says when to retry.
    assert!(!is_github_refusal(&err));

    let url = "https://api.github.com/users/team404/packages";
    let refused = GithubRefused(url.into()).into();
    assert!(is_github_refusal(&refused));
    assert_eq!(error_code(&refused), None);
    let limited = GithubRateLimited(url.into()).into();
    assert!(!is_github_refusal(&limited));
    assert_eq!(error_code(&limited), None);
}

#[tokio::test(flavor = "current_thread")]
async fn test_github_unauthorized_report_names_token_source() {
    // env var known → the message names it and includes the token-guide hint.
    let (port, _count) = spawn_canned_server(vec![unauthorized_response()]).await;
    let url = format!("http://127.0.0.1:{port}/repos/owner/repo/releases");
    let resp = reqwest::Client::new().get(url).send().await.unwrap();
    let status_error = resp
        .error_for_status_ref()
        .expect_err("401 response should be an error");
    let body = resp.text().await.unwrap();
    let err = github_unauthorized_report(
        status_error,
        true,
        Some(&crate::github::TokenSource::EnvVar("GITHUB_TOKEN")),
        &body,
    );
    let msg = format!("{err:?}");

    assert!(
        msg.contains("github auth: yes (token from GITHUB_TOKEN)"),
        "{msg}"
    );
    assert!(is_github_refusal(&err));
    assert!(msg.contains("Bad credentials"), "{msg}");
    assert!(
        msg.contains("token in `GITHUB_TOKEN` was rejected by GitHub (401 Unauthorized)"),
        "{msg}"
    );
    assert!(msg.contains("github-tokens.html"), "{msg}");
}

#[tokio::test(flavor = "current_thread")]
async fn test_github_unauthorized_report_names_non_env_token_sources() {
    let sources = [
        (crate::github::TokenSource::TokensFile, "github_tokens.toml"),
        (crate::github::TokenSource::GhCli, "gh CLI (hosts.yml)"),
        (
            crate::github::TokenSource::CredentialCommand,
            "credential_command",
        ),
        (crate::github::TokenSource::GithubOauth, "GitHub OAuth"),
        (
            crate::github::TokenSource::GitCredential,
            "git credential fill",
        ),
    ];
    let (port, _count) = spawn_canned_server(vec![unauthorized_response(); sources.len()]).await;
    let url = format!("http://127.0.0.1:{port}/repos/owner/repo/releases");

    for (source, label) in sources {
        let resp = reqwest::Client::new().get(&url).send().await.unwrap();
        let status_error = resp.error_for_status_ref().unwrap_err();
        let body = resp.text().await.unwrap();
        let msg = format!(
            "{:?}",
            github_unauthorized_report(status_error, true, Some(&source), &body)
        );

        assert!(
            msg.contains(&format!("github auth: yes (token from {label})")),
            "{msg}"
        );
        assert!(
            msg.contains(&format!("token from {label} was rejected by GitHub")),
            "{msg}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn test_github_unauthorized_report_without_known_source() {
    // Token used but source unknown → generic auth "yes" and generic hint;
    // no token → auth "no" and no hint.
    let (port, _count) =
        spawn_canned_server(vec![unauthorized_response(), unauthorized_response()]).await;
    let url = format!("http://127.0.0.1:{port}/repos/owner/repo/releases");

    let resp = reqwest::Client::new().get(&url).send().await.unwrap();
    let status_error = resp.error_for_status_ref().unwrap_err();
    let body = resp.text().await.unwrap();
    let used_msg = format!(
        "{:?}",
        github_unauthorized_report(status_error, true, None, &body)
    );
    assert!(used_msg.contains("github auth: yes"), "{used_msg}");
    assert!(!used_msg.contains("token from"), "{used_msg}");
    assert!(used_msg.contains("configured GitHub token"), "{used_msg}");

    let resp = reqwest::Client::new().get(&url).send().await.unwrap();
    let status_error = resp.error_for_status_ref().unwrap_err();
    let body = resp.text().await.unwrap();
    let anon_msg = format!(
        "{:?}",
        github_unauthorized_report(status_error, false, None, &body)
    );
    assert!(anon_msg.contains("github auth: no"), "{anon_msg}");
    assert!(!anon_msg.contains("hint:"), "{anon_msg}");
}

#[tokio::test(flavor = "current_thread")]
async fn test_github_unauthorized_report_ignores_source_when_no_auth_sent() {
    // A GitHub token env var may be present in the process even when this
    // request sent no Authorization header; it must not be reported as used.
    let (port, _count) = spawn_canned_server(vec![unauthorized_response()]).await;
    let url = format!("http://127.0.0.1:{port}/repos/owner/repo/releases");
    let resp = reqwest::Client::new().get(url).send().await.unwrap();
    let status_error = resp.error_for_status_ref().unwrap_err();
    let body = resp.text().await.unwrap();
    let msg = format!(
        "{:?}",
        github_unauthorized_report(
            status_error,
            false,
            Some(&crate::github::TokenSource::EnvVar("GITHUB_TOKEN")),
            &body
        )
    );

    assert!(msg.contains("github auth: no"), "{msg}");
    assert!(!msg.contains("token from"), "{msg}");
    assert!(!msg.contains("hint:"), "{msg}");
}

#[tokio::test(flavor = "current_thread")]
async fn test_read_bounded_error_body_caps_large_body() {
    // An oversized error body must be truncated during reading, not buffered
    // whole, so a hostile endpoint can't exhaust memory.
    let big_body = "x".repeat(MAX_ERROR_BODY_BYTES + 4096);
    let raw = format!(
        "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        big_body.len(),
        big_body
    );
    let leaked: &'static str = Box::leak(raw.into_boxed_str());
    let (port, _count) = spawn_canned_server(vec![leaked]).await;
    let url = format!("http://127.0.0.1:{port}/repos/owner/repo/releases");
    let resp = reqwest::Client::new().get(url).send().await.unwrap();

    let body = read_bounded_error_body(resp, Duration::from_secs(30)).await;
    assert_eq!(body.len(), MAX_ERROR_BODY_BYTES);
}

#[tokio::test(flavor = "current_thread")]
async fn test_read_bounded_error_body_honors_deadline() {
    // A response body that trickles forever (staying under the byte cap and
    // the idle read_timeout) must still be abandoned at the deadline instead
    // of blocking indefinitely.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            // Read the request first: a response sent before the client has
            // written its request is an `UnexpectedMessage` to hyper.
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            // No Content-Length + `close` → body is read until EOF, which the
            // server never sends; it just trickles one byte at a time.
            let _ = sock
                .write_all(b"HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n")
                .await;
            loop {
                if sock.write_all(b"x").await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    });
    let url = format!("http://127.0.0.1:{port}/repos/owner/repo/releases");
    let resp = reqwest::Client::new().get(url).send().await.unwrap();

    let start = tokio::time::Instant::now();
    let body = read_bounded_error_body(resp, Duration::from_millis(150)).await;
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "read must stop at the deadline"
    );
    assert!(
        body.is_empty(),
        "timed-out read yields no body, got {body:?}"
    );
}

#[test]
fn test_netrc_should_apply_treats_netrc_as_fallback() {
    // No existing auth → netrc fills in (normal fallback).
    assert!(netrc_should_apply(false, false));
    // Explicit auth (e.g. forge token) on a same-host request →
    // netrc must NOT clobber it. This is the regression guard for
    // private GitHub release-asset downloads where a netrc github
    // entry was overriding the resolved Bearer token.
    assert!(!netrc_should_apply(false, true));
    // Host changed via URL replacement → existing auth was built for the
    // original host, so netrc (scoped to the new host) wins.
    assert!(netrc_should_apply(true, true));
    assert!(netrc_should_apply(true, false));
}

fn basic_netrc_headers() -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(AUTHORIZATION, HeaderValue::from_static("Basic bmV0cmM="));
    h
}

fn auth_value(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(AUTHORIZATION)
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect()
}

#[test]
fn test_apply_netrc_keeps_forge_token_on_un_redirected_url() {
    // Regression: a netrc entry for api.github.com must NOT override the
    // Bearer forge token when the URL was not rewritten. Previously this
    // clobbered the token and broke private release-asset downloads.
    let url: Url = "https://api.github.com/repos/o/r/releases/assets/1"
        .parse()
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer forge-token"),
    );

    let out = apply_netrc_credentials(headers, &url, &url, basic_netrc_headers());
    // Exactly one Authorization header, still the forge token.
    assert_eq!(auth_value(&out), vec!["Bearer forge-token".to_string()]);
}

#[test]
fn test_apply_netrc_fills_in_when_no_existing_auth() {
    let url: Url = "https://example.com/file".parse().unwrap();
    let out = apply_netrc_credentials(HeaderMap::new(), &url, &url, basic_netrc_headers());
    assert_eq!(auth_value(&out), vec!["Basic bmV0cmM=".to_string()]);
}

#[test]
fn test_apply_netrc_overrides_existing_auth_when_url_redirected() {
    // #7164 use case: a URL replacement redirected the request to a
    // private mirror. The pre-existing auth header was built for the
    // original host, so netrc (scoped to the new host) must win — and
    // replace, not duplicate, the Authorization header.
    let original: Url = "https://public.example.com/file".parse().unwrap();
    let redirected: Url = "https://mirror.internal/file".parse().unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer stale"));

    let out = apply_netrc_credentials(headers, &original, &redirected, basic_netrc_headers());
    assert_eq!(auth_value(&out), vec!["Basic bmV0cmM=".to_string()]);
}

#[test]
fn test_apply_netrc_leaves_a_url_login_alone() {
    // A replacement rule's `user:pass@` login, which reqwest sends as
    // Authorization, is not replaced by netrc for the mirror.
    let original: Url = "https://public.example.com/file".parse().unwrap();
    let redirected: Url = "https://user:pw@mirror.internal/file".parse().unwrap();
    let out = apply_netrc_credentials(
        HeaderMap::new(),
        &original,
        &redirected,
        basic_netrc_headers(),
    );
    assert!(auth_value(&out).is_empty());
    // nor is a login the user wrote into the URL itself
    let url: Url = "https://user:pw@example.com/file".parse().unwrap();
    let out = apply_netrc_credentials(HeaderMap::new(), &url, &url, basic_netrc_headers());
    assert!(auth_value(&out).is_empty());
    // but a URL with only a user name takes the password from netrc
    let url: Url = "https://user@example.com/file".parse().unwrap();
    let out = apply_netrc_credentials(HeaderMap::new(), &url, &url, basic_netrc_headers());
    assert_eq!(auth_value(&out), vec!["Basic bmV0cmM=".to_string()]);
}

#[test]
fn netrc_entry_is_used_only_for_the_user_a_url_names() {
    let basic = |login: &str, password: &str| {
        let credentials = BASE64_STANDARD.encode(format!("{login}:{password}"));
        Some(HeaderValue::from_str(&format!("Basic {credentials}")).unwrap())
    };
    let url: Url = "https://example.com/file".parse().unwrap();
    assert_eq!(netrc_authorization(&url, "user", "pw"), basic("user", "pw"));
    let url: Url = "https://user@example.com/file".parse().unwrap();
    assert_eq!(netrc_authorization(&url, "user", "pw"), basic("user", "pw"));
    assert_eq!(netrc_authorization(&url, "other", "pw"), None);
    let url: Url = "https://a%40b@example.com/file".parse().unwrap();
    assert_eq!(netrc_authorization(&url, "a@b", "pw"), basic("a@b", "pw"));
    // The name is compared decoded, however the URL encodes it.
    let url: Url = "https://%75ser@example.com/file".parse().unwrap();
    assert_eq!(netrc_authorization(&url, "user", "pw"), basic("user", "pw"));
    assert_eq!(netrc_authorization(&url, "%75ser", "pw"), None);
    // A name that does not decode takes no entry.
    let url: Url = "https://%FF@example.com/file".parse().unwrap();
    assert_eq!(url.username(), "%FF");
    assert_eq!(netrc_authorization(&url, "%FF", "pw"), None);
    assert_eq!(netrc_authorization(&url, "\u{FFFD}", "pw"), None);
    // `+` in a user name is a plus sign, not a space.
    let url: Url = "https://user+tag@example.com/file".parse().unwrap();
    assert_eq!(
        netrc_authorization(&url, "user+tag", "pw"),
        basic("user+tag", "pw")
    );
    // A URL that has its own password keeps it.
    let url: Url = "https://user:other@example.com/file".parse().unwrap();
    assert_eq!(netrc_authorization(&url, "user", "pw"), None);
}

/// Credentials stay with the host and port they were written for. A scheme
/// change between the default ports keeps them, so the downgrade check refuses
/// the request rather than sending it without them.
#[test]
fn credentials_stay_only_on_the_host_and_port_they_were_written_for() {
    for (original, rewritten, kept) in [
        (
            "https://api.example.com/f",
            "https://api.example.com/mirror/f",
            true,
        ),
        (
            "https://api.example.com/f",
            "https://api.example.com:443/f",
            true,
        ),
        (
            "https://api.example.com/f",
            "http://api.example.com/f",
            true,
        ),
        (
            "https://api.example.com/f",
            "https://api.example.com:8443/f",
            false,
        ),
        (
            "http://api.example.com:3000/f",
            "http://api.example.com:4000/f",
            false,
        ),
        (
            "http://api.example.com:3000/f",
            "http://api.example.com/f",
            false,
        ),
        (
            "https://user:pw@api.example.com/f",
            "https://user:pw@api.example.com:8443/f",
            false,
        ),
        (
            "https://api.example.com/f",
            "https://mirror.example.com/f",
            false,
        ),
    ] {
        let original: Url = original.parse().unwrap();
        let url: Url = rewritten.parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Bearer origin-token"),
        );
        headers.insert("x-api-key", HeaderValue::from_static("secret"));

        clear_cross_host_credentials(&mut headers, &original, &url);

        assert_eq!(
            headers.contains_key(AUTHORIZATION),
            kept,
            "{original} -> {rewritten}"
        );
        assert_eq!(
            headers.contains_key("x-api-key"),
            kept,
            "{original} -> {rewritten}"
        );
    }
}

/// The login on a URL rewritten for another server is the one the rule wrote,
/// since `apply_url_replacements` leaves the URL's own login behind, so it stays
/// even when it equals the original URL's login.
#[test]
fn test_cross_host_replacement_clears_headers_and_keeps_the_rule_login() {
    let original: Url = "https://user:password@public.example.com/file"
        .parse()
        .unwrap();
    let redirected: Url = "https://user:password@mirror.internal/file"
        .parse()
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer stale"));
    headers.insert("x-api-key", HeaderValue::from_static("secret"));
    headers.insert("x-request-id", HeaderValue::from_static("keep-me"));

    clear_cross_host_credentials(&mut headers, &original, &redirected);

    assert!(!headers.contains_key(AUTHORIZATION));
    assert!(!headers.contains_key("x-api-key"));
    assert_eq!(headers["x-request-id"], "keep-me");
}

/// A replacement on the same host but another port is another server, so it
/// gets none of the original request's credential headers. The original URL's
/// login is not carried there either: `apply_url_replacements` leaves it off
/// a URL on another server (see
/// `test_rules_never_move_a_url_login_into_the_rewritten_url`).
#[test]
fn test_same_host_replacement_on_another_port_clears_credentials() {
    let original: Url = "http://mirror.example.com/file".parse().unwrap();
    for replacement in [
        "http://mirror.example.com:8080/file",
        "https://mirror.example.com:8443/file",
    ] {
        let replaced: Url = replacement.parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer stale"));
        headers.insert("x-mirror-token", HeaderValue::from_static("secret"));
        headers.insert("x-request-id", HeaderValue::from_static("keep-me"));

        clear_cross_host_credentials(&mut headers, &original, &replaced);

        assert!(!headers.contains_key(AUTHORIZATION), "{replacement}");
        assert!(!headers.contains_key("x-mirror-token"), "{replacement}");
        assert_eq!(headers["x-request-id"], "keep-me");
    }

    // the default port written out, and a change of scheme between the
    // defaults, stay on the same server: the credentials stay, so that a
    // downgrade is refused rather than sent without them
    for replacement in [
        "http://mirror.example.com:80/other",
        "https://mirror.example.com/file",
    ] {
        let same: Url = replacement.parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer kept"));
        clear_cross_host_credentials(&mut headers, &original, &same);
        assert_eq!(headers[AUTHORIZATION], "Bearer kept", "{replacement}");
    }
}

/// netrc names a host, so its login for the original host is not sent to
/// another port of it, where another server answers.
#[test]
fn test_same_host_replacement_on_another_port_takes_no_netrc_login() {
    let original: Url = "https://mirror.example.com/file".parse().unwrap();
    let rewritten: Url = "https://mirror.example.com:8443/file".parse().unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer original"));
    clear_cross_host_credentials(&mut headers, &original, &rewritten);

    let out = replacement_netrc_credentials(headers, &original, &rewritten, || {
        panic!("netrc was looked up for another server")
    })
    .unwrap();
    assert!(!out.contains_key(AUTHORIZATION));

    // the same server still takes it, and another host takes its own
    let out =
        replacement_netrc_credentials(HeaderMap::new(), &original, &original, basic_netrc_headers)
            .unwrap();
    assert_eq!(out[AUTHORIZATION], "Basic bmV0cmM=");
    let mirror: Url = "https://other.example.com/file".parse().unwrap();
    let out =
        replacement_netrc_credentials(HeaderMap::new(), &original, &mirror, basic_netrc_headers)
            .unwrap();
    assert_eq!(out[AUTHORIZATION], "Basic bmV0cmM=");
}

/// An HTTPS-to-HTTP rewrite that keeps the host refuses to send the host's
/// netrc login in the clear, as it refuses the original credentials. One to
/// another host still takes that host's login (#7164).
#[test]
fn test_same_host_https_to_http_replacement_refuses_a_netrc_login() {
    let original: Url = "https://mirror.example.com/file".parse().unwrap();
    let downgraded: Url = "http://mirror.example.com/file".parse().unwrap();

    let err = replacement_netrc_credentials(
        HeaderMap::new(),
        &original,
        &downgraded,
        basic_netrc_headers,
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("refusing to send credentials over an HTTPS-to-HTTP URL replacement"),
        "{err}"
    );

    // without a netrc entry the downgrade goes ahead without credentials
    let out =
        replacement_netrc_credentials(HeaderMap::new(), &original, &downgraded, HeaderMap::new)
            .unwrap();
    assert!(out.is_empty());

    let mirror: Url = "http://mirror.internal/file".parse().unwrap();
    let out =
        replacement_netrc_credentials(HeaderMap::new(), &original, &mirror, basic_netrc_headers)
            .unwrap();
    assert_eq!(out[AUTHORIZATION], "Basic bmV0cmM=");
}

#[test]
fn test_apply_netrc_keeps_forge_token_on_same_host_path_rewrite() {
    // A URL replacement that only rewrites the path/query on the SAME host
    // must not let netrc override the forge token: the token is still valid
    // for that host, and netrc is host-scoped anyway.
    let original: Url = "https://github.com/o/r/releases/download/v1/f.tar.gz"
        .parse()
        .unwrap();
    let rewritten: Url = "https://github.com/o/r/releases/download/v1/f-linux.tar.gz"
        .parse()
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer forge-token"),
    );

    let out = apply_netrc_credentials(headers, &original, &rewritten, basic_netrc_headers());
    assert_eq!(auth_value(&out), vec!["Bearer forge-token".to_string()]);
}

#[test]
fn test_rejects_credentials_on_https_to_http_replacement() {
    let original: Url = "https://public.example.com/file".parse().unwrap();
    let rewritten: Url = "http://mirror.internal/file".parse().unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer secret"));

    let err = ensure_secure_replacement_credentials(&original, &rewritten, &headers).unwrap_err();
    assert!(err.to_string().contains("refusing to send credentials"));
    let mut cookie_headers = HeaderMap::new();
    cookie_headers.insert(COOKIE, HeaderValue::from_static("session=secret"));
    assert!(ensure_secure_replacement_credentials(&original, &rewritten, &cookie_headers).is_err());
    let mut api_key_headers = HeaderMap::new();
    api_key_headers.insert("x-api-key", HeaderValue::from_static("secret"));
    assert!(
        ensure_secure_replacement_credentials(&original, &rewritten, &api_key_headers).is_err()
    );
    let rewritten_with_credentials: Url =
        "http://user:password@mirror.internal/file".parse().unwrap();
    assert!(
        ensure_secure_replacement_credentials(
            &original,
            &rewritten_with_credentials,
            &HeaderMap::new(),
        )
        .is_err()
    );
    assert!(
        ensure_secure_replacement_credentials(&original, &rewritten, &HeaderMap::new()).is_ok()
    );
    assert!(
        ensure_secure_replacement_credentials(
            &"http://public.example.com/file".parse().unwrap(),
            &rewritten,
            &headers,
        )
        .is_ok()
    );
}

#[test]
fn unscoped_credential_detection_ignores_headers_reqwest_already_strips() {
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer secret"));
    headers.insert(COOKIE, HeaderValue::from_static("session=secret"));
    headers.insert("x-request-id", HeaderValue::from_static("keep-me"));
    assert!(!has_unscoped_credential(&headers));

    headers.insert("x-api-key", HeaderValue::from_static("secret"));
    assert!(has_unscoped_credential(&headers));

    ForwardRules::default().retain_for(
        &mut headers,
        &Url::parse("https://origin.test/").unwrap(),
        &Url::parse("https://elsewhere.test/").unwrap(),
    );
    assert!(!headers.contains_key(AUTHORIZATION));
    assert!(!headers.contains_key("x-api-key"));
    assert_eq!(headers["x-request-id"], "keep-me");
}

#[test]
fn user_headers_replace_host_auth_headers_instead_of_appending() {
    // `TextRequest::send` starts from the host's automatic token and extends it with
    // the caller's headers; the caller's `Authorization` must be the only one sent.
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer automatic"));
    let mut user = HeaderMap::new();
    user.insert(AUTHORIZATION, HeaderValue::from_static("Bearer configured"));
    headers.extend(user);
    let values = headers.get_all(AUTHORIZATION).iter().collect::<Vec<_>>();
    assert_eq!(values, ["Bearer configured"]);
}

#[test]
fn header_digest_depends_on_values_without_exposing_them() {
    let mut a = HeaderMap::new();
    a.insert(AUTHORIZATION, HeaderValue::from_static("Bearer one"));
    let mut b = HeaderMap::new();
    b.insert(AUTHORIZATION, HeaderValue::from_static("Bearer two"));
    assert_ne!(header_digest(&a), header_digest(&b));
    assert_eq!(header_digest(&a), header_digest(&a.clone()));
    assert!(!header_digest(&a).contains("one"));
}

#[test]
fn forward_hosts_accept_exact_hosts_and_subdomain_wildcards_only() {
    for ok in ["cdn.example.com", "*.example.com", "localhost"] {
        assert!(is_valid_forward_host(ok), "{ok}");
    }
    for bad in [
        "",
        "*",
        "*.",
        "*.*.com",
        "a*.com",
        "example.com:443",
        "https://x.com",
        ".x.com",
        "x.com.",
    ] {
        assert!(!is_valid_forward_host(bad), "{bad}");
    }
    let patterns = vec![
        "cdn.example.com".to_string(),
        "*.assets.example.com".to_string(),
    ];
    assert!(host_matches_any(&patterns, "cdn.example.com"));
    assert!(host_matches_any(&patterns, "CDN.example.com"));
    let mixed = vec!["*.Assets.EXAMPLE.com".to_string()];
    assert!(host_matches_any(&mixed, "a.assets.example.com"));
    assert!(host_matches_any(&mixed, "A.ASSETS.example.com"));
    assert!(host_matches_any(&patterns, "a.assets.example.com"));
    assert!(host_matches_any(&patterns, "a.b.assets.example.com"));
    // A wildcard is for subdomains: neither the bare suffix nor a lookalike matches.
    assert!(!host_matches_any(&patterns, "assets.example.com"));
    assert!(!host_matches_any(&patterns, "evilassets.example.com"));
    assert!(!host_matches_any(&patterns, "cdn.example.com.evil.test"));
}

#[test]
fn forward_rules_keep_only_listed_headers_on_listed_https_hosts() {
    let key = HeaderName::from_static("x-api-key");
    let mut headers = HeaderMap::new();
    headers.insert(&key, HeaderValue::from_static("secret"));
    headers.insert("x-other-token", HeaderValue::from_static("secret"));
    headers.insert("x-request-id", HeaderValue::from_static("keep-me"));
    let (rule_name, rule_value) =
        forward_rule_header(&key, &["cdn.example.com".to_string()]).unwrap();
    headers.insert(rule_name, rule_value);

    let (mut real, rules) = split_forward_rules(&headers);

    // A retry sends the request again, so the rules must survive a round trip.
    let mut resent = real.clone();
    rules.attach_to(&mut resent);
    let (resent_real, resent_rules) = split_forward_rules(&resent);
    assert_eq!(resent_real, real);
    assert_eq!(resent_rules.0, rules.0);
    assert!(
        real.keys()
            .all(|name| !name.as_str().starts_with(FORWARD_RULE_PREFIX))
    );
    assert!(rules.applies_to(&real));

    // An unlisted host loses every credential, the listed header included.
    let from = Url::parse("https://origin.test/x").unwrap();
    let mut elsewhere = real.clone();
    rules.retain_for(
        &mut elsewhere,
        &from,
        &Url::parse("https://other.example.com/x").unwrap(),
    );
    assert!(!elsewhere.contains_key(&key) && !elsewhere.contains_key("x-other-token"));
    assert_eq!(elsewhere["x-request-id"], "keep-me");

    // A listed host over plain HTTP is refused after an HTTPS hop, but a chain that was
    // plain HTTP from the start may stay that way.
    let mut plain = real.clone();
    let plain_next = Url::parse("http://cdn.example.com/x").unwrap();
    rules.retain_for(&mut plain, &from, &plain_next);
    assert!(!plain.contains_key(&key));
    let mut http_chain = real.clone();
    rules.retain_for(
        &mut http_chain,
        &Url::parse("http://origin.test/x").unwrap(),
        &plain_next,
    );
    assert_eq!(http_chain["x-api-key"], "secret");

    // Only the listed header reaches a listed HTTPS host.
    rules.retain_for(
        &mut real,
        &from,
        &Url::parse("https://cdn.example.com/x").unwrap(),
    );
    assert_eq!(real["x-api-key"], "secret");
    assert!(!real.contains_key("x-other-token"));
}

/// The steps `send_once_inner` takes for a request to `api.example.com` that is sent
/// to `sent_to` and then redirected to the host a forward rule names.
fn redirected_headers(headers: &HeaderMap, sent_to: &str) -> HeaderMap {
    let original = Url::parse("https://api.example.com/release").unwrap();
    let url = Url::parse(sent_to).unwrap();
    let (headers, forward_rules) = split_forward_rules(headers);
    let mut final_headers = headers.clone();
    clear_cross_host_credentials(&mut final_headers, &original, &url);
    let redirect_rules = forward_rules.scoped_to(&final_headers);
    let mut final_headers =
        apply_netrc_credentials(final_headers, &original, &url, basic_netrc_headers());
    redirect_rules.retain_for(
        &mut final_headers,
        &url,
        &Url::parse("https://cdn.example.com/blob").unwrap(),
    );
    final_headers
}

#[test]
fn forward_rules_do_not_pass_to_netrc_credentials_of_a_replacement_host() {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer origin-token"),
    );
    let (rule_name, rule_value) =
        forward_rule_header(&AUTHORIZATION, &["cdn.example.com".to_string()]).unwrap();
    headers.insert(rule_name, rule_value);

    // The rule was written for the origin's token, which the replacement dropped, so
    // the mirror's netrc login stays on the mirror.
    let redirected = redirected_headers(&headers, "https://mirror.internal/release");
    assert!(!redirected.contains_key(AUTHORIZATION), "{redirected:?}");
}

#[test]
fn forward_rules_still_carry_a_header_the_request_kept() {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer origin-token"),
    );
    let (rule_name, rule_value) =
        forward_rule_header(&AUTHORIZATION, &["cdn.example.com".to_string()]).unwrap();
    headers.insert(rule_name, rule_value);

    // Without a replacement the token is still there, so the rule still carries it.
    let redirected = redirected_headers(&headers, "https://api.example.com/release");
    assert_eq!(redirected[AUTHORIZATION], "Bearer origin-token");
}

/// A GitHub API URL gets the user's token on the strength of its host alone.
/// `without_host_auth` is for a URL a third party chose, and sends none.
#[tokio::test(flavor = "multi_thread")]
async fn text_request_without_host_auth_sends_no_forge_token() {
    /// Holds the lock the token override needs and clears the override in `Drop`.
    struct TokenOverride {
        _lock: std::sync::MutexGuard<'static, ()>,
    }
    impl Drop for TokenOverride {
        fn drop(&mut self) {
            *crate::github::test_support::TOKENS_FILE_OVERRIDE
                .write()
                .unwrap() = None;
        }
    }

    let (port, _, requests) = spawn_recording_server(vec![ok_response(), ok_response()]).await;
    let settings_lock = crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
    let github_env_lock = crate::testing::lock_ignoring_poison(&crate::github::TEST_ENV_LOCK);
    // The loopback server stands in for an Enterprise Server the user listed,
    // whose `/api/v3` URLs get the token from any caller.
    let mut settings = mise_settings::SettingsPartial::empty();
    settings.github.enterprise_hosts = Some(vec!["127.0.0.1".to_string()]);
    crate::testing::reset_settings(Some(settings));
    let _settings = SettingsGuard {
        _lock: settings_lock,
    };
    let mut tokens = std::collections::HashMap::new();
    tokens.insert("127.0.0.1".to_string(), "ghp_operator".to_string());
    *crate::github::test_support::TOKENS_FILE_OVERRIDE
        .write()
        .unwrap() = Some(tokens);
    let _token = TokenOverride {
        _lock: github_env_lock,
    };

    let url = format!("http://127.0.0.1:{port}/api/v3/repos/owner/private/contents/key");
    let client = Client::new(Duration::from_secs(3), ClientKind::Http).unwrap();
    client.get_text_request(&url).send().await.unwrap();
    client
        .get_text_request(&url)
        .without_host_auth()
        .send()
        .await
        .unwrap();

    let requests = requests.lock().unwrap();
    let with_host_auth = requests[0].to_ascii_lowercase();
    let without_host_auth = requests[1].to_ascii_lowercase();
    assert!(
        with_host_auth.contains("authorization: bearer ghp_operator"),
        "{with_host_auth}"
    );
    // Only the forge token is checked: a developer's netrc may hold a login for
    // the loopback host, which `without_host_auth` does not turn off.
    assert!(
        !without_host_auth.contains("ghp_operator")
            && !without_host_auth.contains("authorization: bearer"),
        "{without_host_auth}"
    );
    // the Contents API media type stays, so the file comes back as text, not JSON
    for request in [&with_host_auth, &without_host_auth] {
        assert!(
            request.contains("accept: application/vnd.github.raw"),
            "{request}"
        );
    }
}

/// On a host a project tool's URL named, no GitHub token is looked up, so a
/// token that cannot be sent in a header does not fail the request either.
#[test]
fn host_auth_headers_resolve_no_token_for_a_denied_host() {
    /// Clears the token override and the denied hosts in `Drop`.
    struct Cleanup {
        _lock: std::sync::MutexGuard<'static, ()>,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            *crate::github::test_support::TOKENS_FILE_OVERRIDE
                .write()
                .unwrap() = None;
            crate::untrusted_hosts::reset();
        }
    }

    let settings_lock = crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
    let github_env_lock = crate::testing::lock_ignoring_poison(&crate::github::TEST_ENV_LOCK);
    let mut settings = mise_settings::SettingsPartial::empty();
    settings.github.enterprise_hosts = Some(vec!["ghe.denied.invalid".to_string()]);
    crate::testing::reset_settings(Some(settings));
    let _settings = SettingsGuard {
        _lock: settings_lock,
    };
    let mut tokens = std::collections::HashMap::new();
    tokens.insert("ghe.denied.invalid".to_string(), "bad\ntoken".to_string());
    *crate::github::test_support::TOKENS_FILE_OVERRIDE
        .write()
        .unwrap() = Some(tokens);
    let _cleanup = Cleanup {
        _lock: github_env_lock,
    };

    let url = Url::parse("https://ghe.denied.invalid/api/v3/repos/o/r/releases/assets/1").unwrap();
    // the token is resolved, and fails, while the host is not denied
    assert!(host_auth_headers(&url).is_err());
    crate::untrusted_hosts::deny_netrc_for_url("https://ghe.denied.invalid/tool.tar.gz");
    let headers = host_auth_headers(&url).unwrap();
    assert!(!headers.contains_key(AUTHORIZATION));
    assert_eq!(headers["accept"], "application/octet-stream");
}

#[test]
fn with_host_auth_layers_configured_headers_over_automatic_ones() {
    let url = Url::parse("https://example.com/file").unwrap();
    let mut user = HeaderMap::new();
    user.insert(AUTHORIZATION, HeaderValue::from_static("Bearer configured"));
    user.insert("x-extra", HeaderValue::from_static("1"));
    let merged = with_host_auth(&url, &user).unwrap();
    assert_eq!(merged.get_all(AUTHORIZATION).iter().count(), 1);
    assert_eq!(merged[AUTHORIZATION], "Bearer configured");
    assert_eq!(merged["x-extra"], "1");
}

#[test]
fn a_raw_content_404_with_a_token_is_retried_without_it() {
    let raw = Url::parse("https://raw.githubusercontent.com/o/r/abc/SKILL.md").unwrap();
    let mut with_token = HeaderMap::new();
    with_token.insert(AUTHORIZATION, HeaderValue::from_static("Bearer ghp_stale"));

    assert_eq!(
        raw_content_token_to_drop(&raw, StatusCode::NOT_FOUND, &with_token),
        Some("ghp_stale")
    );
    // Only a 404, only with a token, and only on raw.githubusercontent.com:
    // the API's 401 has its own report, and other hosts' 404s are real.
    assert_eq!(
        raw_content_token_to_drop(&raw, StatusCode::OK, &with_token),
        None
    );
    assert_eq!(
        raw_content_token_to_drop(&raw, StatusCode::NOT_FOUND, &HeaderMap::new()),
        None
    );
    let api = Url::parse("https://api.github.com/repos/o/r/contents/SKILL.md").unwrap();
    assert_eq!(
        raw_content_token_to_drop(&api, StatusCode::NOT_FOUND, &with_token),
        None
    );
    let other = Url::parse("https://example.com/o/r/abc/SKILL.md").unwrap();
    assert_eq!(
        raw_content_token_to_drop(&other, StatusCode::NOT_FOUND, &with_token),
        None
    );

    let msg = rejected_raw_token_warning(Some(&crate::github::TokenSource::EnvVar("GITHUB_TOKEN")));
    assert!(
        msg.contains("did not accept the token in `GITHUB_TOKEN`"),
        "{msg}"
    );
    assert!(msg.contains("mise token github"), "{msg}");
    assert!(
        rejected_raw_token_warning(None).contains("configured GitHub token"),
        "{}",
        rejected_raw_token_warning(None)
    );
}

const NOT_FOUND_RESPONSE: &str =
    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const SKILL_RESPONSE: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 6\r\nConnection: close\r\n\r\nskill\n";

/// A client that sends raw.githubusercontent.com to the local test server.
/// The server speaks plain HTTP, which is why the retry matches the host
/// whatever the scheme.
fn raw_content_client(port: u16) -> Client {
    let timeout = Duration::from_secs(3);
    // Downloads ask for `identity` and go through the undecoded client, which
    // must resolve the host to the test server as well.
    let resolved = |decode: bool| {
        Client::_new_with(decode)
            .no_proxy()
            .resolve(
                "raw.githubusercontent.com",
                std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            )
            .read_timeout(timeout)
            .connect_timeout(timeout)
            .build()
            .unwrap()
    };
    Client {
        reqwest: Ok(resolved(true)),
        manual_redirects: Default::default(),
        undecoded: std::sync::OnceLock::from(Ok(resolved(false))),
        undecoded_manual_redirects: Default::default(),
        timeout,
        read_timeout: Some(timeout),
        downgrade: Downgrade::Refuse,
        kind: ClientKind::Http,
    }
}

async fn get_raw_content_with_token(
    responses: Vec<&'static str>,
) -> (
    Result<String>,
    usize,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    let (port, count, requests) = spawn_recording_server(responses).await;
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer ghp-stale"));
    let result = raw_content_client(port)
        .get_text_request(format!(
            "http://raw.githubusercontent.com:{port}/o/r/abc/SKILL.md"
        ))
        .headers(&headers)
        .send()
        .await;
    (
        result,
        count.load(std::sync::atomic::Ordering::SeqCst),
        requests,
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_raw_content_404_is_fetched_again_without_the_token() {
    let (result, count, requests) =
        get_raw_content_with_token(vec![NOT_FOUND_RESPONSE, SKILL_RESPONSE, SKILL_RESPONSE]).await;

    assert_eq!(result.unwrap(), "skill\n");
    assert_eq!(count, 2);
    let requests = requests.lock().unwrap();
    assert!(
        requests[0]
            .to_ascii_lowercase()
            .contains("authorization: bearer ghp-stale"),
        "{}",
        requests[0]
    );
    assert!(
        !requests[1].to_ascii_lowercase().contains("authorization:"),
        "{}",
        requests[1]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_raw_content_404_without_the_token_is_still_a_404() {
    let (result, count, requests) = get_raw_content_with_token(vec![NOT_FOUND_RESPONSE; 6]).await;

    let err = result.unwrap_err();
    assert!(format!("{err:#}").contains("404"), "{err:#}");
    // One request with the token and one without; neither the outer retry
    // loop nor the retry itself sends the token, or anything, again.
    assert_eq!(count, 2);
    let requests = requests.lock().unwrap();
    assert!(
        !requests[1].to_ascii_lowercase().contains("authorization:"),
        "{}",
        requests[1]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_retry_after_a_raw_content_404_leaves_the_token_out() {
    let _guard = set_test_http_retries(1);
    let (port, count, requests) = spawn_recording_server(vec![
        NOT_FOUND_RESPONSE,
        truncated_download_response(),
        resumed_download_response(),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("artifact");
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer ghp-stale"));

    raw_content_client(port)
        .download_file_with_headers(
            format!("http://raw.githubusercontent.com:{port}/o/r/abc/artifact"),
            &destination,
            &headers,
            None,
        )
        .await
        .unwrap();

    assert_eq!(std::fs::read(&destination).unwrap(), b"helloworld");
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 3);
    let requests = requests.lock().unwrap();
    assert!(
        requests[0]
            .to_ascii_lowercase()
            .contains("authorization: bearer ghp-stale"),
        "{}",
        requests[0]
    );
    // The truncated body fails the first attempt; the resumed one keeps its
    // range headers but not the token GitHub already turned down.
    let resumed = requests[2].to_ascii_lowercase();
    assert!(!requests[1].to_ascii_lowercase().contains("authorization:"));
    assert!(!resumed.contains("authorization:"), "{resumed}");
    assert!(resumed.contains("range: bytes=5-"), "{resumed}");
    assert!(resumed.contains("if-range: \"artifact-v1\""), "{resumed}");
}
