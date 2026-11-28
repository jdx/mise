use super::*;

#[test]
fn cache_keys_omit_api_url_credentials() {
    // The key names a persisted cache file, and its path is logged; a
    // credential in `api_url` must not be spelled in it.
    let api = "https://bot:t0ken@ghe.example.com/api/v3";
    assert!(!releases_cache_key(api, "owner/foo", true).contains("t0ken"));
    assert!(!release_cache_key(api, "owner/foo", "v1.0.0", false).contains("t0ken"));
}

#[test]
fn releases_cache_key_separates_the_suffix_collision() {
    let api = "https://api.github.com";

    // The pair a `-with-assets` suffix would collapse. This cache is global
    // and persisted, so a collision serves one repository the other's
    // releases.
    assert_ne!(
        releases_cache_key(api, "owner/foo", true),
        releases_cache_key(api, "owner/foo-with-assets", false)
    );

    // The flag still separates one repository from itself...
    assert_ne!(
        releases_cache_key(api, "owner/foo", true),
        releases_cache_key(api, "owner/foo", false)
    );
    // ...the api_url still separates two hosts...
    assert_ne!(
        releases_cache_key(api, "owner/foo", false),
        releases_cache_key("https://github.example.com/api/v3", "owner/foo", false)
    );
    // ...and the same inputs still land on the same entry.
    assert_eq!(
        releases_cache_key(api, "owner/foo", true),
        releases_cache_key(api, "owner/foo", true)
    );
}

#[test]
fn release_cache_key_separates_names_kebab_case_collapses() {
    let api = "https://api.github.com";
    let key = release_cache_key(api, "hasura/graphql-engine", "v2.40.0", false);
    // Kebab-casing turns `/`, `-`, `.`, `_` and a case change into one `-`, so
    // these would all share the persisted entry of one repository's release.
    for (repo, tag) in [
        ("hasura-graphql/engine", "v2.40.0"),
        ("hasura/graphqlEngine", "v2.40.0"),
        ("hasura/graphql.engine", "v2.40.0"),
        ("hasura/graphql-engine-v2", "40.0"),
    ] {
        assert_ne!(
            key,
            release_cache_key(api, repo, tag, false),
            "{repo} {tag}"
        );
    }
    assert_eq!(
        key,
        release_cache_key(api, "hasura/graphql-engine", "v2.40.0", false)
    );
}

#[test]
fn stopping_stable_release_ignores_assets_unless_asked() {
    let mut assetless = make_release("v1.0.0");
    let mut nightly = make_release("v2.0.0-nightly");
    nightly.prerelease = true;
    let releases = vec![nightly, assetless.clone()];

    // A caller that keeps every release stops here, exactly as before.
    assert!(has_stopping_stable_release(&releases, false));

    // The `github:` backend does not: it will drop `v1.0.0` from the
    // listing, so stopping on it would hide an installable stable release
    // sitting on the next page.
    assert!(!has_stopping_stable_release(&releases, true));

    assetless.assets = vec![asset("tool-x86_64-unknown-linux-gnu.tar.gz")];
    assert!(has_stopping_stable_release(&[assetless], true));
}

#[test]
fn stopping_stable_release_still_rejects_drafts_and_prereleases() {
    // Assets do not promote a draft or a prerelease into a stopping point.
    let mut draft = make_release("v1.0.0");
    draft.draft = true;
    draft.assets = vec![asset("tool.tar.gz")];

    let mut prerelease = make_release("v2.0.0");
    prerelease.prerelease = true;
    prerelease.assets = vec![asset("tool.tar.gz")];

    let releases = vec![draft, prerelease];
    assert!(!has_stopping_stable_release(&releases, true));
    assert!(!has_stopping_stable_release(&releases, false));
}

#[test]
fn release_date_prefers_published_at() {
    let mut release = make_release("v1.0.0");
    release.created_at = "2026-06-28T17:38:00Z".into();
    release.published_at = Some("2026-08-06T09:16:56Z".into());

    assert_eq!(release.released_at(), "2026-08-06T09:16:56Z");
}

#[test]
fn release_date_falls_back_to_created_at() {
    let mut release = make_release("v1.0.0");
    release.created_at = "2026-06-28T17:38:00Z".into();

    assert_eq!(release.released_at(), "2026-06-28T17:38:00Z");
}

#[test]
fn release_without_published_at_remains_deserializable() {
    let release: GithubRelease = serde_json::from_value(serde_json::json!({
        "tag_name": "v1.0.0",
        "draft": false,
        "prerelease": false,
        "created_at": "2026-06-28T17:38:00Z",
        "assets": []
    }))
    .unwrap();

    assert_eq!(release.released_at(), "2026-06-28T17:38:00Z");
}

#[test]
fn test_build_revision_selects_highest() {
    let releases = vec![
        make_release("3.3.11"),
        make_release("3.3.11-1"),
        make_release("3.3.11-2"),
        make_release("3.3.10-1"),
    ];
    let best = pick_best_build_revision(releases, "3.3.11").unwrap();
    assert_eq!(best.tag_name, "3.3.11-2");
}

#[test]
fn test_numeric_build_revision_selects_highest_without_base_fallback() {
    let releases = vec![
        make_release("3.3.11"),
        make_release("3.3.11-1"),
        make_release("3.3.11-2"),
        make_release("3.3.10-1"),
    ];
    let best = pick_best_numeric_build_revision(releases, "3.3.11").unwrap();
    assert_eq!(best.tag_name, "3.3.11-2");

    let releases = vec![make_release("3.3.11"), make_release("3.3.10-1")];
    assert!(pick_best_numeric_build_revision(releases, "3.3.11").is_none());
}

/// RubyInstaller2 tags releases `RubyInstaller-<version>-<revision>`, so the
/// caller passes the prefixed tag as the "version" (discussion #5227). The
/// prefix comparison must also keep 3.4.4 from matching 3.4.10.
#[test]
fn test_numeric_build_revision_handles_prefixed_tags() {
    let releases = vec![
        make_release("RubyInstaller-3.4.4-1"),
        make_release("RubyInstaller-3.4.4-2"),
        make_release("RubyInstaller-3.4.10-1"),
    ];
    let best = pick_best_numeric_build_revision(releases, "RubyInstaller-3.4.4").unwrap();
    assert_eq!(best.tag_name, "RubyInstaller-3.4.4-2");
}

#[test]
fn test_build_revision_falls_back_to_base() {
    let releases = vec![make_release("3.3.11"), make_release("3.3.10-1")];
    let best = pick_best_build_revision(releases, "3.3.11").unwrap();
    assert_eq!(best.tag_name, "3.3.11");
}

#[test]
fn test_build_revision_no_match() {
    let releases = vec![make_release("3.3.10"), make_release("3.3.10-1")];
    let best = pick_best_build_revision(releases, "3.3.11");
    assert!(best.is_none());
}

#[test]
fn test_build_revision_ignores_non_numeric_suffix() {
    let releases = vec![
        make_release("3.3.11"),
        make_release("3.3.11-rc1"),
        make_release("3.3.11-1"),
    ];
    let best = pick_best_build_revision(releases, "3.3.11").unwrap();
    assert_eq!(best.tag_name, "3.3.11-1");
}

// A whole release list is searched by tag name alone: the highest numeric
// `-N` of exactly this version wins, and neither the bare tag, another
// version sharing the prefix, nor a non-numeric suffix counts.
#[test]
fn test_best_numeric_build_revision_tag() {
    let tags = [
        "3.3.10-9",
        "3.3.1-7",
        "3.3.0-rc1",
        "3.3.0-6",
        "3.3.0",
        "3.3.0-5",
        "3.3.0-10",
    ];
    assert_eq!(
        best_numeric_build_revision_tag(tags.into_iter(), "3.3.0"),
        Some("3.3.0-10")
    );
    assert_eq!(
        best_numeric_build_revision_tag(tags.into_iter(), "3.3.1"),
        Some("3.3.1-7")
    );
    assert_eq!(
        best_numeric_build_revision_tag(["3.3.0", "3.3.0-rc1"].into_iter(), "3.3.0"),
        None
    );
}

// jdx/ruby publishes Ruby previews as GitHub pre-releases. Selection must
// pick the highest build revision of one without a tag lookup.
#[tokio::test]
async fn test_build_revision_selection_accepts_prerelease_flagged_releases() {
    let releases = vec![
        make_prerelease("4.1.0-preview1"),
        make_prerelease("4.1.0-preview1-1"),
    ];
    let (release, found_build_revision) = pick_release_with_build_revision_status(
        releases,
        "owner/never-fetched",
        "4.1.0-preview1",
        false,
        true,
    )
    .await
    .unwrap();
    assert_eq!(release.tag_name, "4.1.0-preview1-1");
    assert!(found_build_revision);
}

// The two listings differ only in whether `prerelease: true` releases survive:
// the Ruby precompiled paths need the one that keeps them.
#[tokio::test]
async fn test_prerelease_listing_variants_differ_only_in_prereleases() {
    let mut server = mockito::Server::new_async().await;
    let base = server.url();
    let repo = "owner/prerelease-variants";
    let body = vec![make_prerelease("4.1.0-preview1-1"), make_release("3.4.0-1")];
    let _mock = server
        .mock("GET", format!("/repos/{repo}/releases").as_str())
        .match_query(mockito::Matcher::Any)
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(serde_json::to_string(&body).unwrap())
        .create_async()
        .await;

    let all = list_releases_including_prereleases_from_url(&base, repo, false)
        .await
        .unwrap();
    assert!(all.iter().any(|r| r.tag_name == "4.1.0-preview1-1"));
    let stable = list_releases_from_url(&base, repo).await.unwrap();
    assert!(!stable.iter().any(|r| r.tag_name == "4.1.0-preview1-1"));
    assert!(stable.iter().any(|r| r.tag_name == "3.4.0-1"));
}

/// Resets settings when dropped, holding the settings lock until then.
struct SettingsGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Drop for SettingsGuard {
    fn drop(&mut self) {
        crate::testing::reset_settings(None);
    }
}

/// A mock server standing in for `host` through `url_replacements`.
async fn replace_host(host: &str) -> (SettingsGuard, mockito::ServerGuard) {
    use confique::Layer;

    let guard = SettingsGuard {
        _lock: crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK),
    };
    let server = mockito::Server::new_async().await;
    let mut settings = mise_settings::SettingsPartial::empty();
    settings.url_replacements = Some(indexmap::IndexMap::from([(host.to_string(), server.url())]));
    settings.http_retries = Some(0);
    crate::testing::reset_settings(Some(settings));
    (guard, server)
}

// jdx/ruby's `3.3.0-6` is its 103rd release: the first page of the listing
// has no build revision of 3.3.0, and mise-versions' whole release list
// names the one to fetch by tag.
#[tokio::test]
async fn test_build_revision_beyond_the_listing_is_found_in_the_whole_list() {
    let (_settings, mut server) = replace_host("https://mise-versions.jdx.dev").await;
    let repo = format!("owner/whole-list-{}", server.socket_address().port());
    let listed = |tag: &str| serde_json::json!({"tag": tag, "date": null, "prerelease": false, "asset_count": 1});
    let whole_list = server
        .mock("GET", format!("/data/github/{repo}/releases.json").as_str())
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "source": "releases",
                "fetched_at": null,
                "releases": [listed("3.4.0-1"), listed("3.3.0-6"), listed("3.3.0"), listed("3.3.0-5")],
                "truncated": false,
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let release = server
        .mock(
            "GET",
            format!("/api/github/repos/{repo}/releases/3.3.0-6").as_str(),
        )
        .with_header("content-type", "application/json")
        .with_body(serde_json::to_string(&make_release("3.3.0-6")).unwrap())
        .expect(1)
        .create_async()
        .await;

    let (found, found_build_revision) = pick_release_with_build_revision_status(
        vec![make_release("3.4.0-1")],
        &repo,
        "3.3.0",
        true,
        true,
    )
    .await
    .unwrap();
    assert_eq!(found.tag_name, "3.3.0-6");
    assert!(found_build_revision);
    whole_list.assert_async().await;
    release.assert_async().await;
}

// Without mise-versions, the release pages are read until the build revision
// turns up, skipping drafts and, for a stable-only lookup, prereleases.
#[tokio::test]
async fn test_build_revision_beyond_the_listing_is_found_by_paging() {
    let (_settings, mut server) = replace_host(API_URL).await;
    let repo = format!("owner/paged-{}", server.socket_address().port());
    let pages = [
        vec![make_release("3.4.0-1")],
        vec![
            GithubRelease {
                draft: true,
                ..make_release("3.3.0-8")
            },
            make_prerelease("3.3.0-7"),
            make_release("3.3.0-6"),
        ],
        vec![make_release("3.3.0-5")],
    ];
    let mut mocks = Vec::new();
    for (index, releases) in pages.iter().enumerate() {
        let path = if index == 0 {
            format!("/repos/{repo}/releases?per_page=100")
        } else {
            format!("/paged-page-{}", index + 1)
        };
        let mut mock = server
            .mock("GET", path.as_str())
            .with_header("content-type", "application/json")
            .with_body(serde_json::to_string(releases).unwrap())
            .expect(1);
        if index + 1 < pages.len() {
            mock = mock.with_header(
                "link",
                format!("<{}/paged-page-{}>; rel=\"next\"", server.url(), index + 2).as_str(),
            );
        }
        mocks.push(mock.create_async().await);
    }

    let (found, found_build_revision) = pick_release_with_build_revision_status(
        vec![make_release("3.4.0-1")],
        &repo,
        "3.3.0",
        true,
        false,
    )
    .await
    .unwrap();
    assert_eq!(found.tag_name, "3.3.0-6");
    assert!(found_build_revision);
    for mock in mocks {
        mock.assert_async().await;
    }
}
