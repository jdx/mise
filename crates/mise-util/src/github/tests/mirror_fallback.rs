use super::*;

fn unavailable(status: Option<u16>) -> jdx_err::Report {
    crate::versions_host::VersionsHostUnavailable {
        status,
        message: format!("mise-versions failed with {status:?}"),
        html_body: false,
    }
    .into()
}

/// Runs [`mirror_or_github`] over `mirrored`, recording whether GitHub was
/// asked; GitHub answers `github`.
async fn fallback(
    mirrored: jdx_err::Result<Option<&'static str>>,
    github: jdx_err::Result<Option<&'static str>>,
) -> (jdx_err::Result<Option<&'static str>>, bool) {
    let asked = std::cell::Cell::new(false);
    let got = mirror_or_github("GitHub release o/r@v1", mirrored, async || {
        asked.set(true);
        github
    })
    .await;
    (got, asked.get())
}

#[tokio::test]
async fn test_mirror_errors_are_retried_on_github() {
    // No connection or a timeout, rate limited, and every 5xx.
    for status in [None, Some(429), Some(500), Some(502), Some(503), Some(504)] {
        let (got, asked) = fallback(Err(unavailable(status)), Ok(Some("github"))).await;
        assert!(asked, "status {status:?}");
        assert_eq!(got.unwrap(), Some("github"), "status {status:?}");
    }
}

#[tokio::test]
async fn test_mirror_answers_are_not_retried_on_github() {
    // Found, a 404, and an empty answer are all mise-versions' to give.
    for mirrored in [Some("mirror"), None, Some("")] {
        let (got, asked) = fallback(Ok(mirrored), Ok(Some("github"))).await;
        assert!(!asked, "{mirrored:?}");
        assert_eq!(got.unwrap(), mirrored);
    }
}

#[tokio::test]
async fn test_mirror_failures_github_cant_fix_are_not_retried() {
    // A 403 (the mirror disabled or restricted), another 4xx, and an answer
    // that doesn't check out.
    for err in [
        unavailable(Some(403)),
        unavailable(Some(400)),
        jdx_err::err!("mise-versions answered for o/r@v1 with release v2"),
    ] {
        let (got, asked) = fallback(Err(err), Ok(Some("github"))).await;
        assert!(!asked);
        let message = format!("{:#}", got.unwrap_err());
        assert!(message.contains("use_versions_host = false"), "{message}");
    }
}

#[tokio::test]
async fn test_a_failed_retry_names_both_failures() {
    let (got, asked) = fallback(
        Err(unavailable(Some(503))),
        Err(jdx_err::err!(
            "HTTP status client error (403 Forbidden) for url (https://api.github.com/repos/o/r/releases/tags/v1)"
        )),
    )
    .await;
    assert!(asked);
    let err = got.unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("mise-versions failed with Some(503)"),
        "{message}"
    );
    assert!(
        message.contains("403 Forbidden) for url (https://api.github.com"),
        "{message}"
    );
    // main.rs looks for GitHub's 403 in the Debug output to add its token hint.
    assert!(
        format!("{err:?}")
            .contains("HTTP status client error (403 Forbidden) for url (https://api.github.com")
    );
    // Both sources failing still lets a copy cached earlier stand in.
    assert!(crate::versions_host::is_temporarily_unavailable(&err));
}

#[test]
fn a_file_is_told_apart_after_the_mirror_failed_too() {
    let file = || {
        jdx_err::Report::from(NotADirectory {
            path: "a".into(),
            repo: "o/r".into(),
        })
    };
    let mirror = jdx_err::err!("timed out");
    let retried = |github| {
        jdx_err::Report::from(crate::versions_host::GithubRetryFailed::new(
            "a", &mirror, github,
        ))
        .wrap_err("could not list a")
    };
    assert!(is_not_a_directory(&file().wrap_err("could not list a")));
    assert!(is_not_a_directory(&retried(file())));
    assert!(!is_not_a_directory(&retried(jdx_err::err!("401"))));
}

#[test]
fn github_listing_symlinks_and_submodules_are_retyped_by_mode() {
    let entry = |name: &str| crate::versions_host::GithubContentsEntry {
        name: name.to_string(),
        kind: "file".to_string(),
    };
    let mut dir = RepoDir {
        entries: vec![entry("ci.yml"), entry("link"), entry("sub")],
        private: false,
    };
    retype_by_mode(
        ".github",
        [
            (".github/ci.yml".to_string(), "100644"),
            (".github/link".to_string(), "120000"),
            (".github/sub".to_string(), "160000"),
            ("link".to_string(), "120000"),
        ]
        .into_iter(),
        &mut dir,
    );
    let kinds: Vec<_> = dir.entries.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, ["file", "symlink", "submodule"]);
}

/// The mirror's 400 for a SHA-256 commit would be final, so it is not asked.
#[test]
fn test_mirror_is_asked_for_sha1_commits_only() {
    let (sha1, sha256) = ("a".repeat(40), "a".repeat(64));
    assert_eq!(ListingSource::of(&sha1, true), ListingSource::Mirror);
    assert_eq!(ListingSource::of(&sha256, true), ListingSource::TypedApi);
    for commit in [&sha1, &sha256] {
        assert_eq!(ListingSource::of(commit, false), ListingSource::Api);
    }
}

/// GitHub's listing calls a symlink and a submodule files, which a skill must
/// not hold.
#[tokio::test]
async fn test_sha256_listing_tells_symlinks_and_submodules_from_files() {
    let commit = "a".repeat(64);
    let subtree = "b".repeat(64);
    let mut server = mockito::Server::new_async().await;
    let url = format!(
        "{}/repos/o/sha256/contents/skill?ref={commit}",
        server.url()
    );
    let mut mocks = Vec::new();
    for (path, body) in [
        (
            format!("/repos/o/sha256/contents/skill?ref={commit}"),
            serde_json::json!([
                {"name": "SKILL.md", "type": "file"},
                {"name": "link", "type": "file"},
                {"name": "sub", "type": "file"},
            ]),
        ),
        (
            format!("/repos/o/sha256/git/trees/{commit}"),
            serde_json::json!({"tree": [{"path": "skill", "mode": "040000", "sha": subtree}]}),
        ),
        (
            format!("/repos/o/sha256/git/trees/{subtree}"),
            serde_json::json!({"tree": [
                {"path": "SKILL.md", "mode": "100644", "sha": "1"},
                {"path": "link", "mode": "120000", "sha": "2"},
                {"path": "sub", "mode": "160000", "sha": "3"},
            ]}),
        ),
    ] {
        mocks.push(
            server
                .mock("GET", path.as_str())
                .with_body(body.to_string())
                .create_async()
                .await,
        );
    }
    let dir = typed_repo_dir_from_api(&url, &server.url(), "o/sha256", &commit, "skill")
        .await
        .unwrap();
    let kinds: Vec<_> = dir.entries.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, ["file", "symlink", "submodule"]);
}
