use super::*;

#[tokio::test(flavor = "current_thread")]
async fn test_download_retry_resumes_validated_partial() {
    let _guard = set_test_http_retries(1);
    let (port, count, requests) = spawn_recording_server(vec![
        truncated_download_response(),
        resumed_download_response(),
    ])
    .await;
    let url = format!("http://127.0.0.1:{port}/artifact");
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("artifact");
    let report = RecordingReport::default();
    let client = Client::new(Duration::from_secs(2), ClientKind::Http).unwrap();

    client
        .download_file_with_headers(&url, &destination, &HeaderMap::new(), Some(&report))
        .await
        .unwrap();

    assert_eq!(std::fs::read(&destination).unwrap(), b"helloworld");
    assert_eq!(count.load(Ordering::SeqCst), 2);
    let requests = requests.lock().unwrap();
    let resumed = requests[1].to_ascii_lowercase();
    assert!(resumed.contains("range: bytes=5-"));
    assert!(resumed.contains("if-range: \"artifact-v1\""));
    assert!(resumed.contains("accept-encoding: identity"));
    assert!(report.positions.lock().unwrap().contains(&5));
    assert!(
        report
            .lengths
            .lock()
            .unwrap()
            .iter()
            .all(|length| *length == 10)
    );

    let partial = PartialDownload::new(
        &destination,
        download_request_hash(&url.parse().unwrap(), &HeaderMap::new()),
    )
    .unwrap();
    assert!(!partial.path.exists());
    assert!(!partial.state_path.exists());
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_does_not_reacquire_destination_lock() {
    let (port, count) = spawn_canned_server(vec![ok_response()]).await;
    let url = format!("http://127.0.0.1:{port}/artifact");
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("artifact");
    let _destination_lock = crate::lock_file::LockFile::new(&destination)
        .lock()
        .unwrap();
    let client = Client::new(Duration::from_secs(2), ClientKind::Http).unwrap();

    tokio::time::timeout(
        Duration::from_secs(2),
        client.download_file(&url, &destination, None),
    )
    .await
    .expect("download deadlocked on a lock already held by its caller")
    .unwrap();

    assert_eq!(std::fs::read(&destination).unwrap(), b"OK");
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_retry_resumes_with_last_modified_validator() {
    let _guard = set_test_http_retries(1);
    let (port, count, requests) = spawn_recording_server(vec![
        truncated_last_modified_download_response(),
        resumed_last_modified_download_response(),
    ])
    .await;
    let url = format!("http://127.0.0.1:{port}/artifact");
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("artifact");
    let client = Client::new(Duration::from_secs(2), ClientKind::Http).unwrap();

    client
        .download_file(&url, &destination, None)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&destination).unwrap(), b"helloworld");
    assert_eq!(count.load(Ordering::SeqCst), 2);
    let resumed = requests.lock().unwrap()[1].to_ascii_lowercase();
    assert!(resumed.contains("range: bytes=5-"));
    assert!(resumed.contains("if-range: wed, 21 oct 2015 07:28:00 gmt"));
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_resumes_with_last_modified_beside_an_unquoted_etag() {
    let _guard = set_test_http_retries(1);
    let (port, count, requests) = spawn_recording_server(vec![
        truncated_last_modified_unquoted_etag_download_response(),
        resumed_last_modified_unquoted_etag_download_response(),
    ])
    .await;
    let url = format!("http://127.0.0.1:{port}/artifact");
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("artifact");
    let client = Client::new(Duration::from_secs(2), ClientKind::Http).unwrap();

    client
        .download_file(&url, &destination, None)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&destination).unwrap(), b"helloworld");
    assert_eq!(count.load(Ordering::SeqCst), 2);
    let resumed = requests.lock().unwrap()[1].to_ascii_lowercase();
    assert!(resumed.contains("range: bytes=5-"));
    assert!(resumed.contains("if-range: wed, 21 oct 2015 07:28:00 gmt"));
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_resumes_across_calls_without_storing_secrets() {
    let _guard = set_test_http_retries(0);
    let (port, count, requests) = spawn_recording_server(vec![
        truncated_download_response(),
        resumed_download_response(),
    ])
    .await;
    let url = format!("http://127.0.0.1:{port}/private/artifact.tar.gz?token=url-secret");
    let parsed_url: Url = url.parse().unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer header-secret"),
    );
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("artifact");
    std::fs::write(&destination, b"existing destination").unwrap();
    let partial =
        PartialDownload::new(&destination, download_request_hash(&parsed_url, &headers)).unwrap();
    let client = Client::new(Duration::from_secs(2), ClientKind::Http).unwrap();

    let _err = client
        .download_file_with_headers_metadata(&url, &destination, &headers, None)
        .await
        .unwrap_err();
    // The whole point of the partial: the bytes that arrived before the
    // body was cut short have to be on disk, or the `Range: bytes=5-` at
    // the bottom of this test is asking to resume from somewhere the file
    // does not reach. This was intermittently empty on macOS until the
    // download path started flushing on the failure branch too — do not
    // relax it to a length check.
    assert_eq!(std::fs::read(&partial.path).unwrap(), b"hello");
    let state = std::fs::read_to_string(&partial.state_path).unwrap();
    assert!(!state.contains("url-secret"));
    assert!(!state.contains("header-secret"));
    assert!(state.contains("artifact.tar.gz"));
    assert_eq!(
        std::fs::read(&destination).unwrap(),
        b"existing destination"
    );

    let metadata = client
        .download_file_with_headers_metadata(&url, &destination, &headers, None)
        .await
        .unwrap();
    assert_eq!(
        metadata.effective_filename.as_deref(),
        Some("artifact.tar.gz")
    );
    assert_eq!(std::fs::read(&destination).unwrap(), b"helloworld");
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert!(
        requests.lock().unwrap()[1]
            .to_ascii_lowercase()
            .contains("range: bytes=5-")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_resume_preserves_stored_filename_after_redirect_changes() {
    let _guard = set_test_http_retries(0);
    let (port, count, requests) = spawn_recording_server(vec![
        redirect_to_tar_gz_response(),
        truncated_download_response(),
        redirect_to_zip_response(),
        resumed_download_response(),
    ])
    .await;
    let url = format!("http://127.0.0.1:{port}/download");
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("artifact");
    let client = Client::new(Duration::from_secs(2), ClientKind::Http).unwrap();

    let _ = client
        .download_file_with_headers_metadata(&url, &destination, &HeaderMap::new(), None)
        .await
        .unwrap_err();

    let metadata = client
        .download_file_with_headers_metadata(&url, &destination, &HeaderMap::new(), None)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&destination).unwrap(), b"helloworld");
    assert_eq!(metadata.effective_filename.as_deref(), Some("tool.tar.gz"));
    assert_eq!(count.load(Ordering::SeqCst), 4);
    assert!(
        requests.lock().unwrap()[3]
            .to_ascii_lowercase()
            .contains("range: bytes=5-")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_resume_does_not_adopt_filename_when_initial_hint_missing() {
    let _guard = set_test_http_retries(0);
    let (port, count, requests) = spawn_recording_server(vec![
        truncated_download_response(),
        redirect_to_zip_response(),
        resumed_download_response(),
    ])
    .await;
    let url = format!("http://127.0.0.1:{port}/");
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("artifact");
    let client = Client::new(Duration::from_secs(2), ClientKind::Http).unwrap();

    let _ = client
        .download_file_with_headers_metadata(&url, &destination, &HeaderMap::new(), None)
        .await
        .unwrap_err();

    let metadata = client
        .download_file_with_headers_metadata(&url, &destination, &HeaderMap::new(), None)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&destination).unwrap(), b"helloworld");
    assert_eq!(metadata.effective_filename, None);
    assert_eq!(count.load(Ordering::SeqCst), 3);
    assert!(
        requests.lock().unwrap()[2]
            .to_ascii_lowercase()
            .contains("range: bytes=5-")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_without_validator_restarts_from_zero() {
    let _guard = set_test_http_retries(1);
    let (port, count, requests) = spawn_recording_server(vec![
        truncated_download_without_validator_response(),
        full_download_response(),
    ])
    .await;
    let url = format!("http://127.0.0.1:{port}/artifact");
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("artifact");
    let client = Client::new(Duration::from_secs(2), ClientKind::Http).unwrap();

    client
        .download_file(&url, &destination, None)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&destination).unwrap(), b"helloworld");
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert!(
        !requests.lock().unwrap()[1]
            .to_ascii_lowercase()
            .contains("range:")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_stores_encoded_response_as_sent() {
    use std::io::Write;

    let _guard = set_test_http_retries(0);
    // About 1 KiB on the wire, 1 MiB if it were decoded.
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    gzip.write_all(&vec![0; 1024 * 1024]).unwrap();
    let gzip = gzip.finish().unwrap();
    let mut api_key = HeaderMap::new();
    api_key.insert("x-api-key", HeaderValue::from_static("secret"));
    let client = Client::new(Duration::from_secs(3), ClientKind::Http).unwrap();
    let mut server = mockito::Server::new_async().await;
    let dir = tempfile::tempdir().unwrap();

    // The server ignores the `identity` it was asked for. Bytes that are not
    // a valid stream of the encoding would fail to decode.
    for (encoding, body) in [
        ("gzip", gzip),
        ("zstd", b"not zstd".to_vec()),
        ("br", b"not brotli".to_vec()),
        ("deflate", b"not deflate".to_vec()),
    ] {
        let mock = server
            .mock("GET", format!("/{encoding}").as_str())
            .match_header("accept-encoding", "identity")
            .with_header("content-encoding", encoding)
            .with_body(&body)
            .expect(2)
            .create_async()
            .await;
        let url = format!("{}/{encoding}", server.url());
        // Once through the shared client, once through the one that follows
        // redirects itself.
        for headers in [&HeaderMap::new(), &api_key] {
            let destination = dir.path().join(encoding);
            client
                .download_file_with_headers(&url, &destination, headers, None)
                .await
                .unwrap();
            assert_eq!(std::fs::read(&destination).unwrap(), body, "{encoding}");
        }
        mock.assert_async().await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn test_limited_download_stops_at_its_limit() {
    let _guard = set_test_http_retries(0);
    let client = Client::new(Duration::from_secs(3), ClientKind::Http).unwrap();
    let mut server = mockito::Server::new_async().await;
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("task");

    // A declared length over the limit is refused before anything is written.
    let declared = server
        .mock("GET", "/declared")
        .with_body(vec![b'x'; 9])
        .create_async()
        .await;
    let url = format!("{}/declared", server.url());
    let err = client
        .download_file_limited(&url, &destination, 8, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("is larger than 8 B"), "{err}");
    assert!(!destination.exists());
    declared.assert_async().await;

    // Without a length, the bytes that arrive are counted.
    let chunked = server
        .mock("GET", "/chunked")
        .with_chunked_body(|w| w.write_all(&[b'x'; 9]))
        .create_async()
        .await;
    let url = format!("{}/chunked", server.url());
    let err = client
        .download_file_limited(&url, &destination, 8, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("is larger than 8 B"), "{err}");
    assert!(!destination.exists());
    let partial = PartialDownload::new(
        &destination,
        download_request_hash(&url.parse().unwrap(), &HeaderMap::new()),
    )
    .unwrap();
    assert!(!partial.path.exists());
    chunked.assert_async().await;

    // At the limit is fine.
    client
        .download_file_limited(&url, &destination, 9, None)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&destination).unwrap(), [b'x'; 9]);
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_restarts_when_server_ignores_range() {
    let _guard = set_test_http_retries(0);
    let (port, count, requests) = spawn_recording_server(vec![
        truncated_download_response(),
        full_download_response(),
    ])
    .await;
    let url = format!("http://127.0.0.1:{port}/artifact");
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("artifact");
    let client = Client::new(Duration::from_secs(2), ClientKind::Http).unwrap();

    let _err = client
        .download_file(&url, &destination, None)
        .await
        .unwrap_err();
    client
        .download_file(&url, &destination, None)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&destination).unwrap(), b"helloworld");
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert!(
        requests.lock().unwrap()[1]
            .to_ascii_lowercase()
            .contains("range: bytes=5-")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_restarts_after_invalid_content_range() {
    let _guard = set_test_http_retries(0);
    let (port, count, requests) = spawn_recording_server(vec![
        truncated_download_response(),
        invalid_resumed_download_response(),
        full_download_response(),
    ])
    .await;
    let url = format!("http://127.0.0.1:{port}/artifact");
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("artifact");
    let client = Client::new(Duration::from_secs(2), ClientKind::Http).unwrap();

    let _err = client
        .download_file(&url, &destination, None)
        .await
        .unwrap_err();
    client
        .download_file(&url, &destination, None)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&destination).unwrap(), b"helloworld");
    assert_eq!(count.load(Ordering::SeqCst), 3);
    let requests = requests.lock().unwrap();
    assert!(requests[1].to_ascii_lowercase().contains("range: bytes=5-"));
    assert!(!requests[2].to_ascii_lowercase().contains("range:"));
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_restarts_when_validator_changes() {
    let _guard = set_test_http_retries(0);
    let (port, count, requests) = spawn_recording_server(vec![
        truncated_download_response(),
        changed_validator_download_response(),
        full_download_response(),
    ])
    .await;
    let url = format!("http://127.0.0.1:{port}/artifact");
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("artifact");
    let client = Client::new(Duration::from_secs(2), ClientKind::Http).unwrap();

    let _err = client
        .download_file(&url, &destination, None)
        .await
        .unwrap_err();
    client
        .download_file(&url, &destination, None)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&destination).unwrap(), b"helloworld");
    assert_eq!(count.load(Ordering::SeqCst), 3);
    let requests = requests.lock().unwrap();
    assert!(requests[1].to_ascii_lowercase().contains("range: bytes=5-"));
    assert!(!requests[2].to_ascii_lowercase().contains("range:"));
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_restarts_when_partial_content_has_an_unquoted_etag() {
    restarts_when_partial_content_is(unquoted_validator_download_response()).await;
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_restarts_when_partial_content_has_an_empty_etag() {
    restarts_when_partial_content_is(empty_validator_download_response()).await;
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_restarts_when_partial_content_has_a_future_last_modified() {
    restarts_when_partial_content_is(future_last_modified_download_response()).await;
}

async fn restarts_when_partial_content_is(resumed: &'static str) {
    let _guard = set_test_http_retries(0);
    let (port, count, requests) = spawn_recording_server(vec![
        truncated_download_response(),
        resumed,
        full_download_response(),
    ])
    .await;
    let url = format!("http://127.0.0.1:{port}/artifact");
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("artifact");
    let client = Client::new(Duration::from_secs(2), ClientKind::Http).unwrap();

    let _err = client
        .download_file(&url, &destination, None)
        .await
        .unwrap_err();
    client
        .download_file(&url, &destination, None)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&destination).unwrap(), b"helloworld");
    assert_eq!(count.load(Ordering::SeqCst), 3);
    let requests = requests.lock().unwrap();
    assert!(requests[1].to_ascii_lowercase().contains("range: bytes=5-"));
    assert!(!requests[2].to_ascii_lowercase().contains("range:"));
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_discards_partial_when_request_headers_change() {
    let _guard = set_test_http_retries(0);
    let (port, count, requests) = spawn_recording_server(vec![
        truncated_download_response(),
        full_download_response(),
    ])
    .await;
    let url = format!("http://127.0.0.1:{port}/artifact");
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("artifact");
    let client = Client::new(Duration::from_secs(2), ClientKind::Http).unwrap();
    let mut original_headers = HeaderMap::new();
    original_headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer old"));
    let mut changed_headers = HeaderMap::new();
    changed_headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer new"));

    let _err = client
        .download_file_with_headers(&url, &destination, &original_headers, None)
        .await
        .unwrap_err();
    client
        .download_file_with_headers(&url, &destination, &changed_headers, None)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&destination).unwrap(), b"helloworld");
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert!(
        !requests.lock().unwrap()[1]
            .to_ascii_lowercase()
            .contains("range:")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_recovers_from_unsatisfied_range() {
    let _guard = set_test_http_retries(0);
    let (port, count, requests) = spawn_recording_server(vec![
        truncated_download_response(),
        range_not_satisfiable_response(),
        full_download_response(),
    ])
    .await;
    let url = format!("http://127.0.0.1:{port}/artifact");
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("artifact");
    let client = Client::new(Duration::from_secs(2), ClientKind::Http).unwrap();

    let _err = client
        .download_file(&url, &destination, None)
        .await
        .unwrap_err();
    client
        .download_file(&url, &destination, None)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&destination).unwrap(), b"helloworld");
    assert_eq!(count.load(Ordering::SeqCst), 3);
    let requests = requests.lock().unwrap();
    assert!(requests[1].to_ascii_lowercase().contains("range: bytes=5-"));
    assert!(!requests[2].to_ascii_lowercase().contains("range:"));
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_total_timeout_bounds_trickling_response() {
    let port = spawn_trickling_server().await;
    let url = format!("http://127.0.0.1:{port}/artifact.tar.gz");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("artifact.tar.gz");
    // The server never stops sending, so only the total budget can end the
    // download.
    let client = trickling_client();
    let started_at = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        client.download_file_with_headers_timeout(
            &url,
            &path,
            &HeaderMap::new(),
            None,
            None,
            DownloadLimits {
                time: Duration::from_millis(500),
                ..DownloadLimits::new(DownloadOptions::default(), &HeaderMap::new())
            },
        ),
    )
    .await
    .expect("download timeout regression test exceeded its independent deadline");
    let err = result.unwrap_err();
    let message = err.to_string();

    assert!(started_at.elapsed() < Duration::from_secs(5));
    assert!(
        message.contains("HTTP download timed out after 500.0ms"),
        "{message}"
    );
    assert!(message.contains(&url), "{message}");
    assert!(message.contains("attempt 1"), "{message}");
    assert!(message.contains("bytes received"), "{message}");
    assert!(
        !message.contains("attempt 1, 0 bytes received"),
        "{message}"
    );
    assert!(message.contains("http_download_timeout"), "{message}");
    assert!(message.contains("MISE_HTTP_DOWNLOAD_TIMEOUT"), "{message}");
    assert!(is_unavailable(&err));
    assert!(!is_transient(&err));
    assert!(!path.exists());
}

/// `mise exec`/shims run under prefer-offline, which bounds remote-version
/// lookups to one attempt, but an artifact download they trigger still honors
/// `http_retries` like `mise install` does. See #14259.
#[tokio::test(flavor = "current_thread")]
async fn test_download_retries_under_prefer_offline() {
    let _guard = set_test_prefer_offline(1);
    let (port, count, _requests) = spawn_recording_server(vec![
        truncated_download_response(),
        resumed_download_response(),
    ])
    .await;
    let url = format!("http://127.0.0.1:{port}/artifact");
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("artifact");
    let client = Client::new(Duration::from_secs(2), ClientKind::Http).unwrap();

    client
        .download_file_with_headers(&url, &destination, &HeaderMap::new(), None)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&destination).unwrap(), b"helloworld");
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

/// A download made for one tool scope is not handed to the work of another: a
/// global tool's request may carry netrc credentials that a project tool's does not.
#[tokio::test(flavor = "current_thread")]
async fn test_invocation_downloads_are_kept_apart_by_tool_scope() {
    let client = Client::new(Duration::from_secs(2), ClientKind::Http).unwrap();
    let url = Url::parse("https://files.example.com/tool.tar.gz").unwrap();
    let key =
        || invocation_download_key(&client, &url, &HeaderMap::new(), DownloadOptions::default());
    let outside = key();
    let trusted = crate::untrusted_hosts::with_tool_scope(true, async { key() }).await;
    let untrusted = crate::untrusted_hosts::with_tool_scope(false, async { key() }).await;
    assert_ne!(trusted, untrusted);
    assert_ne!(outside, untrusted);
    assert_ne!(outside, trusted);
    assert_eq!(
        untrusted,
        crate::untrusted_hosts::with_tool_scope(false, async { key() }).await
    );
}

/// The cached text of a URL is kept apart by tool scope both ways: a project tool
/// is not handed a body a global tool fetched with netrc credentials, and a global
/// tool is not handed one a project tool fetched without them.
#[tokio::test(flavor = "current_thread")]
async fn test_cached_text_is_kept_apart_by_tool_scope() {
    let url = Url::parse("https://files.example.com/SHASUMS256.txt").unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("x-extra", HeaderValue::from_static("1"));
    for headers in [HeaderMap::new(), headers] {
        let key = || text_cache_key(&url, &headers);
        let outside = key();
        let trusted = crate::untrusted_hosts::with_tool_scope(true, async { key() }).await;
        let untrusted = crate::untrusted_hosts::with_tool_scope(false, async { key() }).await;
        assert_ne!(trusted, untrusted);
        assert_ne!(outside, untrusted);
        assert_ne!(outside, trusted);
        assert_eq!(
            trusted,
            crate::untrusted_hosts::with_tool_scope(true, async { key() }).await
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_gives_up_on_a_trickling_server_with_alternatives() {
    let _guard = set_test_http_retries(3);
    let port = spawn_trickling_server().await;
    let url = format!("http://127.0.0.1:{port}/artifact");
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("artifact");
    let options = DownloadOptions {
        slow_window: Some(Duration::from_millis(100)),
        ..DownloadOptions::with_alternatives()
    };

    let err = tokio::time::timeout(
        Duration::from_secs(5),
        trickling_client().download_file_linked_with_options(
            &url,
            &destination,
            &HeaderMap::new(),
            None,
            None,
            options,
        ),
    )
    .await
    .expect("kept waiting for a server that trickles")
    .unwrap_err();

    assert!(err.to_string().contains("gave up on"), "{err:#}");
    assert!(!destination.exists());
}

#[tokio::test(flavor = "current_thread")]
async fn test_download_with_alternatives_makes_one_attempt() {
    let _guard = set_test_http_retries(3);
    let (port, count) = spawn_canned_server(vec![server_error_response(), ok_response()]).await;
    let url = format!("http://127.0.0.1:{port}/artifact");
    let dir = tempfile::tempdir().unwrap();
    let client = Client::new(Duration::from_secs(2), ClientKind::Http).unwrap();

    client
        .download_file_linked_with_options(
            &url,
            &dir.path().join("artifact"),
            &HeaderMap::new(),
            None,
            None,
            DownloadOptions::with_alternatives(),
        )
        .await
        .unwrap_err();

    assert_eq!(count.load(Ordering::SeqCst), 1);
}
