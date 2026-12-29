use super::*;

#[tokio::test]
async fn test_pick_reachable_asset_url_keeps_browser_url_when_reachable() {
    // Public repos: the browser URL serves the asset (not HTML), so it is kept and the
    // API endpoint is not used.
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("HEAD", "/asset.tar.gz")
        .with_status(200)
        .with_header("content-type", "application/octet-stream")
        .create_async()
        .await;
    let browser_url = format!("{}/asset.tar.gz", server.url());
    assert_eq!(
        pick_reachable_asset_url(&browser_url, ASSET_API_URL).await,
        browser_url
    );
    mock.assert_async().await;
}
#[tokio::test]
async fn test_pick_reachable_asset_url_falls_back_on_404() {
    // Private repos: the browser URL 404s even with a valid token, so fall back to the
    // API asset endpoint.
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("HEAD", "/asset.tar.gz")
        .with_status(404)
        .create_async()
        .await;
    let browser_url = format!("{}/asset.tar.gz", server.url());
    assert_eq!(
        pick_reachable_asset_url(&browser_url, ASSET_API_URL).await,
        ASSET_API_URL
    );
    mock.assert_async().await;
}
#[tokio::test]
async fn test_pick_reachable_asset_url_falls_back_quickly_on_5xx() {
    // github.com's edge can answer 5xx for a release URL for hours while the API asset
    // endpoint still serves the file. The probe gives up after one retry instead of
    // spending the whole `http_retries` budget.
    struct Restore<'a>(#[allow(dead_code)] std::sync::MutexGuard<'a, ()>);
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            crate::testing::reset_settings(None);
        }
    }
    let _restore = {
        let lock = crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
        let mut settings = <mise_settings::SettingsPartial as confique::Layer>::empty();
        settings.http_retries = Some(5);
        crate::testing::reset_settings(Some(settings));
        Restore(lock)
    };
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("HEAD", "/asset.tar.gz")
        .with_status(504)
        .expect(2)
        .create_async()
        .await;
    let browser_url = format!("{}/asset.tar.gz", server.url());
    assert_eq!(
        pick_reachable_asset_url(&browser_url, ASSET_API_URL).await,
        ASSET_API_URL
    );
    mock.assert_async().await;
}
/// A release link's probe carries the headers built for its browser URL, and a
/// browser URL they cannot be built for (empty or malformed) falls back to the
/// API URL as a failed probe does, rather than failing the request.
#[tokio::test]
async fn test_pick_reachable_release_link_url_builds_probe_headers_for_the_browser_url() {
    // A probe refuses to run offline, so a test switching offline mode on must not run
    // in the middle of this one.
    struct SettingsLock<'a>(#[allow(dead_code)] std::sync::MutexGuard<'a, ()>);
    let _lock = SettingsLock(crate::testing::lock_ignoring_poison(
        &crate::testing::SETTINGS_LOCK,
    ));
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("HEAD", "/SHA256SUMS")
        .match_header("authorization", "Bearer forge")
        .with_status(200)
        .with_header("content-type", "text/plain")
        .create_async()
        .await;
    let browser_url = format!("{}/SHA256SUMS", server.url());
    let built_for = Mutex::new(Vec::new());
    let headers = |url: &str| {
        built_for.lock().unwrap().push(url.to_string());
        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer forge"),
        );
        Ok(headers)
    };
    assert_eq!(
        pick_reachable_release_link_url(&browser_url, ASSET_API_URL, headers).await,
        browser_url
    );
    mock.assert_async().await;
    assert_eq!(*built_for.lock().unwrap(), [browser_url]);

    for browser_url in ["", "not a url"] {
        let failing = |url: &str| -> Result<HeaderMap> { bail!("invalid request URL {url:?}") };
        assert_eq!(
            pick_reachable_release_link_url(browser_url, ASSET_API_URL, failing).await,
            ASSET_API_URL,
            "{browser_url:?}"
        );
    }

    // No probe, no headers.
    let unused = |_: &str| -> Result<HeaderMap> { panic!("no probe is made") };
    assert_eq!(
        pick_reachable_release_link_url(ASSET_API_URL, ASSET_API_URL, unused).await,
        ASSET_API_URL
    );
}

/// Offline, a release link's probe builds no headers, since finding a token
/// can refresh it over the network, and falls back to the API URL as a refused
/// probe does.
#[tokio::test]
async fn test_pick_reachable_release_link_url_builds_no_headers_offline() {
    struct Restore<'a> {
        _lock: std::sync::MutexGuard<'a, ()>,
    }
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            crate::testing::reset_settings(None);
        }
    }
    let _restore = {
        let lock = crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
        let mut settings = <mise_settings::SettingsPartial as confique::Layer>::empty();
        settings.offline = Some(true);
        crate::testing::reset_settings(Some(settings));
        Restore { _lock: lock }
    };
    let unused = |_: &str| -> Result<HeaderMap> { panic!("no headers are built offline") };
    assert_eq!(
        pick_reachable_release_link_url(
            "https://github.com/o/r/releases/download/v1/SHA256SUMS",
            ASSET_API_URL,
            unused
        )
        .await,
        ASSET_API_URL
    );
}
#[tokio::test]
async fn test_pick_reachable_asset_url_falls_back_on_html_login_page() {
    // Some private repos return a 200 HTML login page at the browser URL instead of a
    // 404; that is also treated as unreachable and falls back to the API endpoint.
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("HEAD", "/asset.tar.gz")
        .with_status(200)
        .with_header("content-type", "text/html; charset=utf-8")
        .create_async()
        .await;
    let browser_url = format!("{}/asset.tar.gz", server.url());
    assert_eq!(
        pick_reachable_asset_url(&browser_url, ASSET_API_URL).await,
        ASSET_API_URL
    );
    mock.assert_async().await;
}
#[tokio::test]
async fn test_pick_reachable_asset_url_falls_back_on_uppercase_html_content_type() {
    // HTTP media types are case-insensitive; a `Content-Type` such as `TEXT/HTML` must
    // still be recognized as an auth page and fall back to the API endpoint.
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("HEAD", "/asset.tar.gz")
        .with_status(200)
        .with_header("content-type", "TEXT/HTML; charset=UTF-8")
        .create_async()
        .await;
    let browser_url = format!("{}/asset.tar.gz", server.url());
    assert_eq!(
        pick_reachable_asset_url(&browser_url, ASSET_API_URL).await,
        ASSET_API_URL
    );
    mock.assert_async().await;
}
#[tokio::test]
async fn test_download_uses_scoped_install_env() {
    let _token = GithubTokenGuard::new();
    let mut server = mockito::Server::new_async().await;
    let api_url = ghes_api_url(&server.url());
    let install_env = [(
        "GITHUB_TOKEN".to_string(),
        crate::env_value::EnvValue::from(false),
    )]
    .into_iter()
    .collect();
    let mock = server
        .mock("GET", format!("{API_PATH}/download").as_str())
        .match_header("authorization", mockito::Matcher::Missing)
        .with_status(200)
        .with_body("download")
        .expect(1)
        .create_async()
        .await;
    let tempdir = tempfile::tempdir().unwrap();

    crate::env::with_install_env(install_env, async {
        crate::http::HTTP
            .download_file(
                format!("{api_url}/download"),
                &tempdir.path().join("file"),
                None,
            )
            .await
    })
    .await
    .unwrap();
    mock.assert_async().await;
}
#[tokio::test]
async fn test_release_lookup_encodes_the_tag_as_one_path_segment() {
    // A tag may hold `#` or `/`. Interpolated raw, the first would start a
    // fragment and the second would reach a different path, so neither
    // release could be looked up.
    let mut server = mockito::Server::new_async().await;
    let repo = "owner/tag-encoding-test";
    let tag = "release/2026#1";
    let mock = server
        .mock(
            "GET",
            format!("/repos/{repo}/releases/tags/release%2F2026%231").as_str(),
        )
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(serde_json::to_string(&make_release(tag)).unwrap())
        .expect(1)
        .create_async()
        .await;

    let release = get_release_for_url_with_versions_host(&server.url(), repo, tag, false)
        .await
        .unwrap();
    assert_eq!(release.tag_name, tag);
    mock.assert_async().await;
}

/// The version and what is verified for it follow the release's tag, so a
/// host answering a tag lookup with another release is refused, and the
/// refusal is not cached: the second lookup asks the host again.
#[tokio::test]
async fn test_release_lookup_refuses_a_release_for_another_tag() {
    let mut server = mockito::Server::new_async().await;
    let repo = "owner/tag-mismatch-test";
    let mock = server
        .mock(
            "GET",
            format!("/repos/{repo}/releases/tags/3.27.1").as_str(),
        )
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(serde_json::to_string(&make_release("3.0.0")).unwrap())
        .expect(2)
        .create_async()
        .await;

    for _ in 0..2 {
        let err = get_release_for_url_with_versions_host(&server.url(), repo, "3.27.1", false)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("refusing GitHub release 3.0.0"),
            "{err:#}"
        );
    }
    mock.assert_async().await;
}

/// A release kept in the cache under another tag, as one written before the
/// tag was checked can be, is refused like a fresh answer.
#[tokio::test]
async fn test_cached_release_for_another_tag_is_refused() {
    let server = mockito::Server::new_async().await;
    let repo = "owner/cached-tag-mismatch-test";
    for use_versions_host in [false, true] {
        let key = release_cache_key(&server.url(), repo, "3.27.1", use_versions_host);
        {
            let cache_group = get_release_cache(&key).await;
            let cache = cache_group.get(&key).unwrap();
            cache
                .write(&GithubRelease {
                    assets: vec![make_asset("tool-3.0.0.tar.gz")],
                    ..make_release("3.0.0")
                })
                .unwrap();
        }
        let err = get_release_for_url_with_versions_host(
            &server.url(),
            repo,
            "3.27.1",
            use_versions_host,
        )
        .await
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("refusing GitHub release 3.0.0"),
            "{err:#}"
        );
    }
}

/// An asset ID mise-versions supplied is asked about once. GitHub's answer is
/// recorded, so a later install, offline included, still uses the API URL its
/// download was kept under instead of falling back to the browser URL.
#[tokio::test]
async fn test_confirmed_asset_id_is_remembered() {
    let mut server = mockito::Server::new_async().await;
    let browser_url = "https://github.com/acme/private/releases/download/v1/tool.tar.gz";
    let api_url = format!("{}/repos/acme/private/releases/assets/7101", server.url());
    crate::versions_host::remember_mirrored_asset_api_url(&api_url);
    let mock = server
        .mock("GET", "/repos/acme/private/releases/assets/7101")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "name": "tool.tar.gz",
                "browser_download_url": browser_url,
                "url": api_url,
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    assert_eq!(checked_api_asset_url(browser_url, &api_url).await, api_url);
    mock.assert_async().await;
    // GitHub is gone now, as when offline.
    drop(server);
    assert_eq!(checked_api_asset_url(browser_url, &api_url).await, api_url);

    // Another file of the release is still asked about, and not confirmed.
    let other = "https://github.com/acme/private/releases/download/v1/other.tar.gz";
    assert_eq!(checked_api_asset_url(other, &api_url).await, other);

    let _ = std::fs::remove_file(confirmed_asset_path(browser_url, &api_url));
}

#[tokio::test]
async fn test_resolve_commit_asks_github_only_for_a_name() {
    let sha = "0fcd81954543cce79e4777fda01ad3d32872efcf";
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/repos/o/r/commits/release/1.x")
        .match_header("accept", "application/vnd.github.sha")
        .with_body(sha)
        .expect(1)
        .create_async()
        .await;
    let url = server.url();
    assert_eq!(
        resolve_commit_from(&url, "o/r", "release/1.x")
            .await
            .unwrap(),
        sha
    );
    // a full SHA is its own answer
    assert_eq!(
        resolve_commit_from(&url, "o/r", &sha.to_ascii_uppercase())
            .await
            .unwrap(),
        sha
    );
    mock.assert_async().await;
}

fn sha(digit: char) -> String {
    std::iter::repeat_n(digit, 40).collect()
}

/// `a` is the tip, merged after the cutoff; `e` is a side commit of that merge,
/// older than the cutoff but never the branch's own.
fn history() -> String {
    listed(&[
        ('a', "2026-06-10T00:00:00Z", &['b', 'e']),
        ('e', "2026-06-01T00:00:00Z", &['c']),
        ('b', "2026-06-09T00:00:00Z", &['c']),
        ('c', "2026-05-01T00:00:00Z", &[]),
    ])
}

#[tokio::test]
async fn test_resolve_commit_before_reads_on_for_the_commit_in_use() {
    // a full first page: `a`, the merge, `b` before it, and unrelated filler
    let mut first: Vec<serde_json::Value> = serde_json::from_str(&listed(&[
        ('a', "2026-06-10T00:00:00Z", &['b', 'e']),
        ('b', "2026-06-01T00:00:00Z", &['c']),
    ]))
    .unwrap();
    first.extend((first.len()..HISTORY_PAGE).map(|i| {
        serde_json::json!({
            "sha": format!("{i:040}"),
            "commit": {"committer": {"date": "2026-05-20T00:00:00Z"}},
            "parents": [],
        })
    }));
    let mut server = mockito::Server::new_async().await;
    let _first = server
        .mock("GET", "/repos/o/r/commits")
        .match_query(mockito::Matcher::UrlEncoded("page".into(), "1".into()))
        .with_header("content-type", "application/json")
        .with_body(serde_json::Value::Array(first).to_string())
        .create_async()
        .await;
    let _second = server
        .mock("GET", "/repos/o/r/commits")
        .match_query(mockito::Matcher::UrlEncoded("page".into(), "2".into()))
        .with_header("content-type", "application/json")
        .with_body(listed(&[
            ('e', "2026-05-10T00:00:00Z", &['c']),
            ('c', "2026-05-02T00:00:00Z", &['d']),
            ('d', "2026-05-01T00:00:00Z", &[]),
        ]))
        .create_async()
        .await;
    let url = server.url();
    let resolve = async |keep: char| {
        let cutoff = "2026-06-05T00:00:00Z".parse().unwrap();
        resolve_commit_before_from(&url, "o/r", "HEAD", cutoff, Some(&sha(keep)))
            .await
            .unwrap()
    };
    // a merge brought it in, which only the second page shows
    assert_eq!(resolve('e').await, sha('e'));
    // further back than the first page, but `b` descends from it
    assert_eq!(resolve('d').await, sha('b'));
    // nowhere in the history, so it holds nothing back
    assert_eq!(resolve('f').await, sha('b'));
}

#[tokio::test]
async fn test_resolve_commit_before_stops_looking_for_the_commit_in_use() {
    // every page is full and none holds the commit in use
    let filler = |from: usize| {
        (from..HISTORY_PAGE).map(|i| {
            serde_json::json!({
                "sha": format!("{i:040}"),
                "commit": {"committer": {"date": "2026-05-20T00:00:00Z"}},
                "parents": [],
            })
        })
    };
    let mut first: Vec<serde_json::Value> = serde_json::from_str(&listed(&[
        ('a', "2026-06-10T00:00:00Z", &['b']),
        ('b', "2026-06-01T00:00:00Z", &['c']),
    ]))
    .unwrap();
    first.extend(filler(first.len()));
    let mut server = mockito::Server::new_async().await;
    let _first = server
        .mock("GET", "/repos/o/r/commits")
        .match_query(mockito::Matcher::UrlEncoded("page".into(), "1".into()))
        .with_header("content-type", "application/json")
        .with_body(serde_json::Value::Array(first).to_string())
        .create_async()
        .await;
    let rest = server
        .mock("GET", "/repos/o/r/commits")
        .match_query(mockito::Matcher::Regex("&page=([2-9]|10)(&|$)".into()))
        .with_header("content-type", "application/json")
        .with_body(serde_json::Value::Array(filler(0).collect()).to_string())
        .expect(HISTORY_PAGES - 1)
        .create_async()
        .await;
    let cutoff = "2026-06-05T00:00:00Z".parse().unwrap();
    let resolved =
        resolve_commit_before_from(&server.url(), "o/r", "HEAD", cutoff, Some(&sha('f')))
            .await
            .unwrap();
    assert_eq!(resolved, sha('b'));
    rest.assert_async().await;
}

/// A page of commits as GitHub lists them: id, committer date and parents.
fn listed(commits: &[(char, &str, &[char])]) -> String {
    let commits = commits.iter().map(|(id, date, parents)| {
        serde_json::json!({
            "sha": sha(*id),
            "commit": {"committer": {"date": date}},
            "parents": parents.iter().map(|p| serde_json::json!({"sha": sha(*p)})).collect::<Vec<_>>(),
        })
    });
    serde_json::Value::Array(commits.collect()).to_string()
}

#[tokio::test]
async fn test_resolve_commit_before_stays_when_no_first_parent_is_old_enough() {
    // `c` came in through a merge, and the first parents of a young repository
    // end before the cutoff is reached
    let mut server = mockito::Server::new_async().await;
    let _history = server
        .mock("GET", "/repos/o/r/commits")
        .match_query(mockito::Matcher::Any)
        .with_header("content-type", "application/json")
        .with_body(listed(&[
            ('a', "2026-06-10T00:00:00Z", &['b', 'c']),
            ('b', "2026-06-09T00:00:00Z", &[]),
            ('c', "2026-06-08T00:00:00Z", &['b']),
        ]))
        .create_async()
        .await;
    // neither a tag nor an abbreviated SHA
    let _other = server
        .mock("GET", mockito::Matcher::Regex("/(git|commits/)".into()))
        .with_status(404)
        .create_async()
        .await;
    let url = server.url();
    let resolve = async |keep: Option<char>| {
        let cutoff = "2026-06-05T00:00:00Z".parse().unwrap();
        let keep = keep.map(sha);
        resolve_commit_before_from(&url, "o/r", "HEAD", cutoff, keep.as_deref()).await
    };
    assert_eq!(resolve(Some('c')).await.unwrap(), sha('c'));
    // with nothing in use, or nothing the ref holds, there is no commit to give
    for keep in [None, Some('f')] {
        let err = resolve(keep).await.unwrap_err().to_string();
        assert!(err.contains("has no commit older"), "{err}");
    }
}

#[tokio::test]
async fn test_resolve_commit_before_looks_past_the_first_commit_for_the_one_in_use() {
    // a full first page ends the first parents, and the next holds `c`
    let mut first: Vec<serde_json::Value> = serde_json::from_str(&listed(&[
        ('a', "2026-06-10T00:00:00Z", &['b', 'c']),
        ('b', "2026-06-09T00:00:00Z", &[]),
    ]))
    .unwrap();
    first.extend((first.len()..HISTORY_PAGE).map(|i| {
        serde_json::json!({
            "sha": format!("{i:040}"),
            "commit": {"committer": {"date": "2026-06-08T00:00:00Z"}},
            "parents": [],
        })
    }));
    let mut server = mockito::Server::new_async().await;
    let _first = server
        .mock("GET", "/repos/o/r/commits")
        .match_query(mockito::Matcher::UrlEncoded("page".into(), "1".into()))
        .with_header("content-type", "application/json")
        .with_body(serde_json::Value::Array(first).to_string())
        .create_async()
        .await;
    let second = server
        .mock("GET", "/repos/o/r/commits")
        .match_query(mockito::Matcher::UrlEncoded("page".into(), "2".into()))
        .with_header("content-type", "application/json")
        .with_body(listed(&[('c', "2026-06-07T00:00:00Z", &['b'])]))
        .create_async()
        .await;
    let cutoff = "2026-06-05T00:00:00Z".parse().unwrap();
    let resolved =
        resolve_commit_before_from(&server.url(), "o/r", "HEAD", cutoff, Some(&sha('c')))
            .await
            .unwrap();
    assert_eq!(resolved, sha('c'));
    second.assert_async().await;
}

#[tokio::test]
async fn test_resolve_commit_before_keeps_a_commit_by_ancestry_not_date() {
    // `c`, the first commit, is dated after its descendants
    let mut server = mockito::Server::new_async().await;
    let _history = server
        .mock("GET", "/repos/o/r/commits")
        .match_query(mockito::Matcher::Any)
        .with_header("content-type", "application/json")
        .with_body(listed(&[
            ('a', "2026-06-10T00:00:00Z", &['b', 'e']),
            ('c', "2026-06-01T00:00:00Z", &[]),
            ('b', "2026-05-01T00:00:00Z", &['c']),
            ('e', "2026-04-01T00:00:00Z", &['c']),
        ]))
        .create_async()
        .await;
    let url = server.url();
    let resolve = async |keep: char| {
        let cutoff = "2026-06-05T00:00:00Z".parse().unwrap();
        resolve_commit_before_from(&url, "o/r", "HEAD", cutoff, Some(&sha(keep)))
            .await
            .unwrap()
    };
    // an eligible descendant is taken, though it is dated before the one in use
    assert_eq!(resolve('c').await, sha('b'));
    // and a commit that does not hold the one in use is not, whatever the dates
    assert_eq!(resolve('e').await, sha('e'));
}

#[tokio::test]
async fn test_resolve_commit_before_follows_a_branch_back_to_the_cutoff() {
    let mut server = mockito::Server::new_async().await;
    let _history = server
        .mock("GET", "/repos/o/r/commits")
        .match_query(mockito::Matcher::Any)
        .with_header("content-type", "application/json")
        .with_body(history())
        .create_async()
        .await;
    let _branches = server
        .mock("GET", "/repos/o/r/git/matching-refs/heads/main")
        .with_header("content-type", "application/json")
        .with_body(r#"[{"ref": "refs/heads/main"}]"#)
        .create_async()
        .await;
    let mut refs = vec![];
    for (path, body) in [
        ("heads/v1", r#"[{"ref": "refs/heads/v1-next"}]"#),
        ("tags/v1", r#"[{"ref": "refs/tags/v1"}]"#),
        ("heads/gone", "[]"),
        ("tags/gone", r#"[{"ref": "refs/tags/gone-2"}]"#),
        ("heads/aaaaaaa", "[]"),
        ("tags/aaaaaaa", "[]"),
        ("heads/moved", "[]"),
        ("tags/moved", r#"[{"ref": "refs/tags/moved"}]"#),
    ] {
        let mock = server
            .mock(
                "GET",
                format!("/repos/o/r/git/matching-refs/{path}").as_str(),
            )
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;
        refs.push(mock);
    }
    for (tag, commit) in [("v1", 'a'), ("moved", 'c')] {
        let mock = server
            .mock(
                "GET",
                format!("/repos/o/r/commits/refs/tags/{tag}").as_str(),
            )
            .with_body(sha(commit))
            .create_async()
            .await;
        refs.push(mock);
    }
    let url = server.url();
    let resolve = async |git_ref: &str, cutoff: &str, keep: Option<char>| {
        let keep = keep.map(sha);
        resolve_commit_before_from(
            &url,
            "o/r",
            git_ref,
            cutoff.parse().unwrap(),
            keep.as_deref(),
        )
        .await
    };
    let june = "2026-06-05T00:00:00Z";
    // along the first parents, past the older commit a merge brought in
    assert_eq!(resolve("main", june, None).await.unwrap(), sha('c'));
    assert_eq!(resolve("HEAD", june, None).await.unwrap(), sha('c'));
    // the commit in use is not left for an older one
    assert_eq!(resolve("main", june, Some('b')).await.unwrap(), sha('b'));
    assert_eq!(resolve("main", june, Some('B')).await.unwrap(), sha('b'));
    // nor is one that a merge brought in
    assert_eq!(resolve("main", june, Some('e')).await.unwrap(), sha('e'));
    // a commit the ref no longer holds does not hold it back
    assert_eq!(resolve("main", june, Some('f')).await.unwrap(), sha('c'));
    // a tag names its commit, and so does a SHA cut short
    assert_eq!(resolve("v1", june, None).await.unwrap(), sha('a'));
    assert_eq!(resolve("refs/tags/v1", june, None).await.unwrap(), sha('a'));
    assert_eq!(resolve("aaaaaaa", june, None).await.unwrap(), sha('a'));
    // a branch deleted since its history was read is still held back
    assert_eq!(resolve("gone", june, None).await.unwrap(), sha('c'));
    // and a tag that has replaced one names its own commit, not the old tip
    assert_eq!(resolve("moved", june, None).await.unwrap(), sha('c'));
    assert_eq!(
        resolve("main", "2026-07-01T00:00:00Z", None).await.unwrap(),
        sha('a')
    );
    assert!(resolve("main", "2026-01-01T00:00:00Z", None).await.is_err());
}

#[tokio::test]
async fn list_repo_files_lists_files_and_refuses_a_partial_tree() {
    let mut server = mockito::Server::new_async().await;
    let whole = server
        .mock("GET", "/repos/o/r/git/trees/abc")
        .match_query(mockito::Matcher::UrlEncoded("recursive".into(), "1".into()))
        .with_body(
            r#"{"truncated": false, "tree": [
                {"path": "a", "type": "tree", "mode": "040000"},
                {"path": "a/SKILL.md", "type": "blob", "mode": "100644"},
                {"path": "b", "type": "blob", "mode": "120000"},
                {"path": "sub", "type": "commit", "mode": "160000"}
            ]}"#,
        )
        .create_async()
        .await;
    let files = list_repo_files(&server.url(), "o/r", "abc").await.unwrap();
    assert_eq!(files, vec!["a/SKILL.md"]);
    whole.assert_async().await;

    server
        .mock("GET", "/repos/o/big/git/trees/abc")
        .match_query(mockito::Matcher::Any)
        .with_body(r#"{"truncated": true, "tree": []}"#)
        .create_async()
        .await;
    let err = list_repo_files(&server.url(), "o/big", "abc")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("more files than GitHub lists"));
}

#[test]
fn test_archive_codeload_url() {
    for (url, expected) in [
        (
            "https://github.com/o/r/archive/refs/tags/v1.0.0.tar.gz",
            Some("https://codeload.github.com/o/r/tar.gz/refs/tags/v1.0.0"),
        ),
        (
            "https://github.com/o/r/archive/refs/tags/cli/v1%2B2.tar.gz",
            Some("https://codeload.github.com/o/r/tar.gz/refs/tags/cli/v1%2B2"),
        ),
        ("https://github.com/o/r/archive/refs/tags/v1.0.0.zip", None),
        (
            "https://github.com/o/r/releases/download/v1/archive.tar.gz",
            None,
        ),
        (
            "https://example.com/o/r/archive/refs/tags/v1.0.0.tar.gz",
            None,
        ),
    ] {
        assert_eq!(archive_codeload_url(url).as_deref(), expected, "{url}");
    }
}

/// The API's tarball never has the checksum of the archive at the browser URL,
/// so it is used only when GitHub answers that the archive is not public.
#[tokio::test]
async fn test_pick_reachable_asset_url_for_an_archive() {
    const BROWSER: &str = "https://github.com/o/r/archive/refs/tags/v1.0.0.tar.gz";
    const CODELOAD: &str = "https://codeload.github.com/o/r/tar.gz/refs/tags/v1.0.0";
    const API: &str = "https://api.github.com/repos/o/r/tarball/refs/tags/v1.0.0";

    struct Restore<'a>(#[allow(dead_code)] std::sync::MutexGuard<'a, ()>);
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            crate::testing::reset_settings(None);
        }
    }
    let _restore = Restore(crate::testing::lock_ignoring_poison(
        &crate::testing::SETTINGS_LOCK,
    ));

    // (github.com status, codeload.github.com status if it is asked, picked)
    for (github, codeload, expected) in [
        (200, None, BROWSER),
        (404, None, API),
        (503, Some(200), CODELOAD),
        (503, Some(404), API),
        (503, Some(503), BROWSER),
        // A proxy's refusal says nothing about the archive.
        (503, Some(403), BROWSER),
        (403, Some(200), CODELOAD),
    ] {
        let mut server = mockito::Server::new_async().await;
        let mut settings = <mise_settings::SettingsPartial as confique::Layer>::empty();
        settings.http_retries = Some(0);
        settings.url_replacements = Some(indexmap::IndexMap::from([
            (
                "https://github.com".to_string(),
                format!("{}/github", server.url()),
            ),
            (
                "https://codeload.github.com".to_string(),
                format!("{}/codeload", server.url()),
            ),
        ]));
        crate::testing::reset_settings(Some(settings));
        let github_mock = server
            .mock("HEAD", "/github/o/r/archive/refs/tags/v1.0.0.tar.gz")
            .with_status(github)
            .expect(1)
            .create_async()
            .await;
        let codeload_mock = server
            .mock("HEAD", "/codeload/o/r/tar.gz/refs/tags/v1.0.0")
            .with_status(codeload.unwrap_or(200))
            .expect(usize::from(codeload.is_some()))
            .create_async()
            .await;
        assert_eq!(
            pick_reachable_asset_url(BROWSER, API).await,
            expected,
            "github.com {github}, codeload.github.com {codeload:?}"
        );
        github_mock.assert_async().await;
        codeload_mock.assert_async().await;
    }
}
