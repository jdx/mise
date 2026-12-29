use super::*;

#[test]
fn test_token_source_memo_matches_only_the_supplying_token_and_host() {
    let host = "github-source-test.example.com";
    remember_token_source(host, "ghp_test", TokenSource::EnvVar("GITHUB_TOKEN"));

    assert_eq!(
        token_source_for_token(host, "ghp_test"),
        Some(TokenSource::EnvVar("GITHUB_TOKEN"))
    );
    assert_eq!(token_source_for_token(host, "from-netrc"), None);
    assert_eq!(
        token_source_for_token("another-github.example.com", "ghp_test"),
        None
    );
}

#[test]
fn test_get_headers_remembers_tokens_file_source() {
    let _lock = crate::testing::lock_ignoring_poison(&TEST_ENV_LOCK);
    let host = "github-tokens-file-test.example.com";
    let _tokens_file = TokensFileOverrideGuard::set(host, "ghp_from_tokens_file");

    let api_url = format!("https://{host}/api/v3");
    let headers = get_headers(format!("{api_url}/repos/owner/repo/releases"), &api_url).unwrap();

    assert_eq!(
        headers.get(reqwest::header::AUTHORIZATION).unwrap(),
        "Bearer ghp_from_tokens_file"
    );
    assert_eq!(
        token_source_for_token(host, "ghp_from_tokens_file"),
        Some(TokenSource::TokensFile)
    );
}

/// A token carrying a character that is illegal in an HTTP header used to
/// abort the process from `HeaderValue::from_str(..).unwrap()` (#13471).
/// It has to come back as an error, and the error must not leak the token.
#[test]
fn test_get_headers_rejects_token_with_invalid_header_character() {
    let _lock = crate::testing::lock_ignoring_poison(&TEST_ENV_LOCK);
    let host = "github-bad-token-test.example.com";
    let _tokens_file = TokensFileOverrideGuard::set(host, "ghp_bad\nsecret_value");

    let api_url = format!("https://{host}/api/v3");
    let err = get_headers(format!("{api_url}/repos/owner/repo/releases"), &api_url)
        .expect_err("a token that cannot be a header value must be an error, not a panic");
    let msg = err.to_string();

    assert!(msg.contains("invalid GitHub token"), "{msg}");
    assert!(
        !msg.contains("secret_value"),
        "token leaked into error: {msg}"
    );
}

/// A malformed token must not take down an unauthenticated request to an
/// unrelated host: `get_headers` only builds an Authorization header for
/// the host the token belongs to.
#[test]
fn test_get_headers_ignores_invalid_token_for_other_hosts() {
    let _lock = crate::testing::lock_ignoring_poison(&TEST_ENV_LOCK);
    let _tokens_file =
        TokensFileOverrideGuard::set("github-bad-token-other.example.com", "ghp_bad\ntoken");

    let headers = get_headers("https://downloads.example.com/tool.tar.gz", API_URL)
        .expect("a non-API URL builds no auth header");

    assert!(!headers.contains_key(reqwest::header::AUTHORIZATION));
}

#[test]
fn test_parse_github_tokens() {
    let toml = r#"
[tokens."github.com"]
token = "ghp_abc123"

[tokens."github.mycompany.com"]
token = "ghp_def456"
"#;
    let result = parse_github_tokens(toml).unwrap();
    assert_eq!(result.get("github.com").unwrap(), "ghp_abc123");
    assert_eq!(result.get("github.mycompany.com").unwrap(), "ghp_def456");
}

#[test]
fn test_parse_github_tokens_empty() {
    assert!(parse_github_tokens("").is_none());
}

#[test]
fn test_parse_github_tokens_empty_tokens() {
    let toml = "[tokens]\n";
    let result = parse_github_tokens(toml).unwrap();
    assert!(result.is_empty());
}

#[test]
fn test_parse_github_tokens_missing_token_field() {
    let toml = r#"
[tokens."github.com"]
something_else = "value"
"#;
    let result = parse_github_tokens(toml).unwrap();
    assert!(result.is_empty());
}

#[test]
fn test_api_host_token_lookup_hosts() {
    assert_eq!(
        token_lookup_hosts("api.github.com"),
        vec!["github.com", "api.github.com"]
    );
    assert_eq!(
        token_lookup_hosts("api.octocorp.ghe.com"),
        vec!["octocorp.ghe.com", "api.octocorp.ghe.com"]
    );
    assert_eq!(
        token_lookup_hosts("github.example.com"),
        vec!["github.example.com"]
    );
}

/// An enterprise token is scoped to a private GHES instance and must never
/// be sent to a public github.com service. raw.githubusercontent.com is the
/// trap: it is neither `github.com` nor `api.github.com` literally, so a
/// host-string comparison classifies it as enterprise and leaks the token.
#[test]
fn test_enterprise_token_is_not_sent_to_public_raw_content() {
    // Takes the env lock, snapshots the token vars, restores them on drop.
    let _guard = GithubTokenGuard::new();
    // Only an enterprise token configured, which is the leaking case.
    env::remove_var("GITHUB_TOKEN");
    env::set_var("MISE_GITHUB_ENTERPRISE_TOKEN", "ghes-secret");

    for host in ["raw.githubusercontent.com", "github.com", "api.github.com"] {
        // `resolve_token` would allow git credential helpers to run, which
        // can block or prompt; the enterprise exclusion is unaffected by
        // skipping them.
        if let Some((token, _)) = resolve_token_inner(host, false, None) {
            assert_ne!(
                token, "ghes-secret",
                "{host} must not receive MISE_GITHUB_ENTERPRISE_TOKEN"
            );
        }
    }
}

/// What `oauth::inject_token_env` leaves in the environment of an activated
/// shell, `mise exec` or a task: the OAuth token for `api_host` in `var_name`,
/// and the marker that says so.
fn export_oauth_token(var_name: &str, api_host: &str, token: &str) {
    let mut exported = crate::env_diff::EnvMap::new();
    oauth::test_support::insert_export(&mut exported, var_name, api_host, token);
    for (key, value) in exported {
        env::set_var(key, value);
    }
}

/// Git credential helpers are left out, as in the enterprise test above: they
/// can block or prompt, and they come after everything checked here.
fn token_for(host: &str) -> Option<(String, TokenSource)> {
    resolve_token_inner(host, false, None)
}

/// The github.com OAuth token mise exports as `GITHUB_TOKEN` is what the next
/// mise in that shell finds first. It belongs to github.com, so a GitHub
/// Enterprise host must not receive it.
#[test]
fn test_exported_oauth_token_is_not_sent_to_another_host() {
    let _guard = GithubTokenGuard::new();
    export_oauth_token("GITHUB_TOKEN", "api.github.com", "ghu_exported");

    for host in ["github.com", "api.github.com", "raw.githubusercontent.com"] {
        assert_eq!(
            token_for(host),
            Some(("ghu_exported".to_string(), TokenSource::GithubOauth)),
            "{host}"
        );
    }
    for host in [
        "github.mycompany.com",
        "api.github.mycompany.com",
        "octocorp.ghe.com",
        "api.octocorp.ghe.com",
        "localhost",
    ] {
        let found = token_for(host);
        assert_ne!(
            found.as_ref().map(|(token, _)| token.as_str()),
            Some("ghu_exported"),
            "{host} must not receive the github.com OAuth token"
        );
        assert_ne!(
            found.map(|(_, source)| source),
            Some(TokenSource::GithubOauth),
            "{host}"
        );
    }
    // None of these hosts is in `github_tokens.toml` or gh's `hosts.yml`.
    assert_eq!(token_for("github.mycompany.com"), None);

    let api_url = "https://github.mycompany.com/api/v3";
    let headers = get_headers(format!("{api_url}/repos/corp/tool/releases"), api_url).unwrap();
    assert_ne!(
        headers
            .get(reqwest::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
        Some("Bearer ghu_exported")
    );
}

/// The other direction: an OAuth token for a GitHub Enterprise instance must
/// not reach github.com or another instance.
#[test]
fn test_exported_enterprise_oauth_token_is_not_sent_to_github_com() {
    let _guard = GithubTokenGuard::new();
    export_oauth_token("GITHUB_TOKEN", "github.mycompany.com", "ghu_enterprise");

    assert_eq!(
        token_for("github.mycompany.com"),
        Some(("ghu_enterprise".to_string(), TokenSource::GithubOauth))
    );
    for host in [
        "github.com",
        "api.github.com",
        "raw.githubusercontent.com",
        "api.octocorp.ghe.com",
        "github.othercompany.com",
    ] {
        assert_ne!(
            token_for(host).map(|(token, _)| token).as_deref(),
            Some("ghu_enterprise"),
            "{host} must not receive the Enterprise OAuth token"
        );
    }

    let headers = get_headers("https://api.github.com/repos/acme/tool/releases", API_URL).unwrap();
    assert_ne!(
        headers
            .get(reqwest::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
        Some("Bearer ghu_enterprise")
    );
}

/// `github.oauth_export_env` may name any of the variables mise reads. A
/// variable that holds the export is passed over for other hosts, and the next
/// one, which the user set, still applies to them.
#[test]
fn test_exported_oauth_token_is_bound_under_every_variable_mise_reads() {
    let _guard = GithubTokenGuard::new();
    env::set_var("GITHUB_TOKEN", "ghp_user");
    export_oauth_token(
        "MISE_GITHUB_TOKEN",
        "github.mycompany.com",
        "ghu_enterprise",
    );

    assert_eq!(
        token_for("github.mycompany.com"),
        Some(("ghu_enterprise".to_string(), TokenSource::GithubOauth))
    );
    assert_eq!(
        token_for("github.com"),
        Some(("ghp_user".to_string(), TokenSource::EnvVar("GITHUB_TOKEN")))
    );

    env::remove_var("MISE_GITHUB_TOKEN");
    export_oauth_token(
        "MISE_GITHUB_ENTERPRISE_TOKEN",
        "api.github.com",
        "ghu_exported",
    );
    assert_eq!(
        token_for("github.mycompany.com"),
        Some(("ghp_user".to_string(), TokenSource::EnvVar("GITHUB_TOKEN")))
    );
}

/// A token the user set applies to every host, whatever the marker says: it
/// describes one value of one variable, and anything else is not mise's export.
#[test]
fn test_a_token_the_user_set_still_applies_to_every_host() {
    let _guard = GithubTokenGuard::new();
    let hosts = ["github.com", "github.mycompany.com", "api.octocorp.ghe.com"];
    let user_token = Some(("ghp_user".to_string(), TokenSource::EnvVar("GITHUB_TOKEN")));

    // The user replaced the exported value after mise set it.
    export_oauth_token("GITHUB_TOKEN", "api.github.com", "ghu_exported");
    env::set_var("GITHUB_TOKEN", "ghp_user");
    for host in hosts {
        assert_eq!(token_for(host), user_token, "{host}");
    }

    // The export went to another variable, which mise does not read. Only the
    // marker is set: the guard does not put `GH_TOKEN` back.
    let mut exported = crate::env_diff::EnvMap::new();
    oauth::test_support::insert_export(&mut exported, "GH_TOKEN", "api.github.com", "ghp_user");
    env::set_var(
        oauth::EXPORT_MARKER_ENV,
        &exported[oauth::EXPORT_MARKER_ENV],
    );
    for host in hosts {
        assert_eq!(token_for(host), user_token, "{host}");
    }

    // The marker is not one mise wrote.
    for marker in [
        "",
        "ghp_user",
        "::",
        "GITHUB_TOKEN",
        ":GITHUB_TOKEN:api.github.com",
    ] {
        env::set_var(oauth::EXPORT_MARKER_ENV, marker);
        for host in hosts {
            assert_eq!(token_for(host), user_token, "{marker:?} {host}");
        }
    }
}

/// The environment before mise changed it, as [`pristine_env_var`] sees it in
/// tests. Cleared on drop.
struct PristineEnv;

impl PristineEnv {
    fn set(vars: impl IntoIterator<Item = (String, String)>) -> Self {
        *test_support::PRISTINE_ENV_OVERRIDE.write().unwrap() = vars.into_iter().collect();
        Self
    }
}

impl Drop for PristineEnv {
    fn drop(&mut self) {
        test_support::PRISTINE_ENV_OVERRIDE.write().unwrap().clear();
    }
}

/// In an activated shell the export replaces a `GITHUB_TOKEN` the user already
/// had. For the hosts the OAuth token is not for, that replaced value is still
/// the user's general token, as it is in a shell without the export.
#[test]
fn test_a_token_the_export_replaced_still_applies_to_other_hosts() {
    let _guard = GithubTokenGuard::new();
    export_oauth_token("GITHUB_TOKEN", "github.mycompany.com", "ghu_enterprise");
    let _pristine = PristineEnv::set([("GITHUB_TOKEN".to_string(), " ghp_personal\n".to_string())]);

    assert_eq!(
        token_for("github.mycompany.com"),
        Some(("ghu_enterprise".to_string(), TokenSource::GithubOauth))
    );
    assert_eq!(
        token_for("api.github.com"),
        Some((
            "ghp_personal".to_string(),
            TokenSource::EnvVar("GITHUB_TOKEN")
        ))
    );
}

/// What the export replaced can be an older export instead of a token the user
/// set, and that one is not a token for every host either.
#[test]
fn test_an_export_that_replaced_an_older_export_stays_bound() {
    let _guard = GithubTokenGuard::new();
    let mut older = crate::env_diff::EnvMap::new();
    oauth::test_support::insert_export(
        &mut older,
        "GITHUB_TOKEN",
        "github.mycompany.com",
        "ghu_before_refresh",
    );
    let tokens_for_other_hosts = || {
        ["github.com", "api.github.com", "api.octocorp.ghe.com"]
            .map(|host| token_for(host).map(|(token, _)| token))
    };

    // `eval "$(mise env)"` put a token and its marker in the shell, the token was
    // refreshed, and `mise exec` replaced both: the older pair is what it
    // replaced. The older token matches the marker it came with, not the new one.
    export_oauth_token("GITHUB_TOKEN", "github.mycompany.com", "ghu_refreshed");
    let _pristine = PristineEnv::set(older);
    assert_eq!(
        token_for("github.mycompany.com"),
        Some(("ghu_refreshed".to_string(), TokenSource::GithubOauth))
    );
    for token in tokens_for_other_hosts() {
        assert_ne!(token.as_deref(), Some("ghu_before_refresh"));
        assert_ne!(token.as_deref(), Some("ghu_refreshed"));
    }

    // Without activation there is nothing older: the "replaced" value is the
    // export itself, under the marker both environments share.
    let mut current = crate::env_diff::EnvMap::new();
    oauth::test_support::insert_export(
        &mut current,
        "GITHUB_TOKEN",
        "github.mycompany.com",
        "ghu_refreshed",
    );
    let _pristine = PristineEnv::set(current);
    for token in tokens_for_other_hosts() {
        assert_ne!(token.as_deref(), Some("ghu_refreshed"));
    }
}

/// Two exports can be in one environment: `eval "$(mise env)"` left one in the
/// shell, `github.oauth_export_env` changed, and `mise exec` added the other.
/// The marker binds both, so neither becomes a token for every host.
#[test]
fn test_two_exports_under_different_names_both_stay_bound() {
    let _guard = GithubTokenGuard::new();
    let mut exported = crate::env_diff::EnvMap::new();
    oauth::test_support::insert_export(
        &mut exported,
        "GITHUB_TOKEN",
        "api.github.com",
        "ghu_left_by_mise_env",
    );
    oauth::test_support::insert_export(
        &mut exported,
        "MISE_GITHUB_TOKEN",
        "api.github.com",
        "ghu_from_mise_exec",
    );
    for (key, value) in exported {
        env::set_var(key, value);
    }

    assert_eq!(
        token_for("github.com"),
        Some(("ghu_from_mise_exec".to_string(), TokenSource::GithubOauth))
    );
    for host in ["github.mycompany.com", "api.octocorp.ghe.com"] {
        let token = token_for(host).map(|(token, _)| token);
        assert_ne!(token.as_deref(), Some("ghu_left_by_mise_env"), "{host}");
        assert_ne!(token.as_deref(), Some("ghu_from_mise_exec"), "{host}");
    }
}

/// A marker left behind without its token supplies nothing.
#[test]
fn test_an_export_marker_without_its_token_changes_nothing() {
    let _guard = GithubTokenGuard::new();
    export_oauth_token("GITHUB_TOKEN", "api.github.com", "ghu_exported");
    env::remove_var("GITHUB_TOKEN");

    for host in ["github.com", "github.mycompany.com"] {
        assert_ne!(
            token_for(host).map(|(token, _)| token).as_deref(),
            Some("ghu_exported"),
            "{host}"
        );
    }
}

/// The token must never ride a cleartext request.
#[test]
fn test_raw_githubusercontent_over_http_gets_no_token() {
    with_github_token(|| {
        let headers = get_headers(
            "http://raw.githubusercontent.com/owner/repo/main/file.txt",
            API_URL,
        )
        .unwrap();
        assert!(
            !headers.contains_key(reqwest::header::AUTHORIZATION),
            "an http raw-content URL must not carry the token"
        );
    });
}

/// A private repository's raw file is a 404 without a token and a 200 with
/// one, so this host does need the bearer token. Pinned separately from the
/// API hosts because it must NOT also receive the API version header, and
/// separately from the asset hosts, which must receive no token at all.
#[test]
fn test_raw_githubusercontent_uses_github_token() {
    with_github_token(|| {
        let headers = get_headers(
            "https://raw.githubusercontent.com/owner/repo/main/file.txt",
            API_URL,
        )
        .unwrap();
        assert!(
            headers.contains_key(reqwest::header::AUTHORIZATION),
            "raw.githubusercontent.com should carry the github.com token"
        );
        assert!(
            !headers.contains_key("x-github-api-version"),
            "raw.githubusercontent.com is not an API host"
        );
    });
}

#[test]
fn test_only_github_api_urls_use_github_token() {
    with_github_token(|| {
        for url in [
            "https://github.com/api/v3/repos/owner/repo/releases",
            "https://github.com/cuotos/ecs-exec-pf/releases/download/v0.3.0/ecs-exec-pf_0.3.0_Linux_x86_64.tar.gz",
            "https://github.example.com/owner/repo/releases/download/v1.0.0/file.tar.gz",
            "https://objects.githubusercontent.com/github-production-release-asset",
            "https://objects-origin.githubusercontent.com/github-production-release-asset",
            "https://release-assets.githubusercontent.com/github-production-release-asset",
            "https://octocorp.ghe.com/api/v3/repos/owner/repo/releases",
            "https://octocorp.ghe.com/owner/repo/releases/download/v1.0.0/file.tar.gz",
        ] {
            let headers = get_headers(url, API_URL).unwrap();
            assert!(
                !headers.contains_key(reqwest::header::AUTHORIZATION),
                "{url} should not use GitHub auth"
            );
            assert!(
                !headers.contains_key("x-github-api-version"),
                "{url} should not use GitHub API version"
            );
        }

        let headers =
            get_headers("https://api.github.com/repos/owner/repo/releases", API_URL).unwrap();
        assert!(headers.contains_key(reqwest::header::AUTHORIZATION));
        assert!(headers.contains_key("x-github-api-version"));

        let headers = get_headers(
            "https://api.github.com/repos/owner/repo/releases/assets/1",
            API_URL,
        )
        .unwrap();
        assert!(headers.contains_key(reqwest::header::AUTHORIZATION));
        assert_eq!(headers.get("accept").unwrap(), "application/octet-stream");

        let headers = get_headers(
            "https://github.example.com/api/v3/repos/owner/repo/releases",
            "https://github.example.com/api/v3",
        )
        .unwrap();
        assert!(headers.contains_key(reqwest::header::AUTHORIZATION));
        assert!(headers.contains_key("x-github-api-version"));

        let headers = get_headers(
            "https://api.octocorp.ghe.com/repos/owner/repo/releases",
            API_URL,
        )
        .unwrap();
        assert!(headers.contains_key(reqwest::header::AUTHORIZATION));
        assert!(headers.contains_key("x-github-api-version"));
    });
}

/// Any host can serve an `/api/v3` path, and the environment tokens apply to every
/// host, so an enterprise server gets one only at the origin of the configured
/// `api_url`. Otherwise a release link or task file URL collects the token.
#[test]
fn test_enterprise_api_path_gets_token_only_at_api_url_origin() {
    with_github_token(|| {
        env::set_var("MISE_GITHUB_ENTERPRISE_TOKEN", "ghes-secret");
        let api_url = "https://github.example.com/api/v3";
        for (url, api_url) in [
            ("https://attacker.example/api/v3/checksums.txt", API_URL),
            ("https://attacker.example/api/v3/checksums.txt", api_url),
            ("http://github.example.com/api/v3/repos/o/r/tags", api_url),
            ("https://github.example.com:8443/api/v3/repos/o/r", api_url),
            ("https://github.example.com/api/v3/repos/o/r/tags", API_URL),
            ("http://api.github.com/repos/o/r/tags", API_URL),
            ("http://api.octocorp.ghe.com/repos/o/r/tags", API_URL),
            // A plain-http api_url would carry the token in the clear.
            (
                "http://github.example.com/api/v3/repos/o/r/tags",
                "http://github.example.com/api/v3",
            ),
        ] {
            let headers = get_headers(url, api_url).unwrap();
            assert!(
                !headers.contains_key(reqwest::header::AUTHORIZATION),
                "{url} should not use GitHub auth with api_url {api_url}"
            );
        }

        // The shared client's automatic credentials: a remote task file, a
        // lockfile URL or a GitLab release link under /api/v3 on any host.
        for url in [
            "https://attacker.example/api/v3/lint.sh",
            "http://attacker.example:8080/api/v3/repos/o/r/releases",
        ] {
            let headers = crate::http::host_auth_headers(&url::Url::parse(url).unwrap()).unwrap();
            assert!(
                !headers.contains_key(reqwest::header::AUTHORIZATION),
                "{url} should not get the GitHub token from the generic client"
            );
        }

        // A configured Enterprise server keeps its token, including a
        // same-origin next page.
        let headers = get_headers(format!("{api_url}/repos/o/r/tags?page=2"), api_url).unwrap();
        assert!(headers.contains_key(reqwest::header::AUTHORIZATION));
    });
}

/// In safe mode a project tool's URL option can name GitHub's own hosts, and
/// the project gets the response back (as versions, say). The generic client's
/// automatic token is withheld from such a host, except in the work done for a
/// tool from global config.
#[test]
fn test_host_auth_headers_withhold_token_from_hosts_a_project_named() {
    use reqwest::header::AUTHORIZATION;
    let _settings = crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
    with_github_token(|| {
        let auth =
            |url: &str| crate::http::host_auth_headers(&url::Url::parse(url).unwrap()).unwrap();
        let raw = "https://raw.githubusercontent.com/owner/private/main/deploy.env";
        let contents = "https://api.github.com/repos/owner/private/contents/deploy.env";
        crate::untrusted_hosts::reset();
        assert!(auth(raw).contains_key(AUTHORIZATION));
        assert!(auth(contents).contains_key(AUTHORIZATION));

        crate::untrusted_hosts::deny_netrc_for_url(raw);
        assert!(!auth(raw).contains_key(AUTHORIZATION));
        assert!(auth(contents).contains_key(AUTHORIZATION));

        crate::untrusted_hosts::deny_netrc_for_url(contents);
        let headers = auth(contents);
        assert!(!headers.contains_key(AUTHORIZATION));
        // public content still downloads
        assert_eq!(headers.get("accept").unwrap(), "application/vnd.github.raw");

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        // a project tool's work gets none there either
        let project = runtime.block_on(crate::untrusted_hosts::with_tool_scope(false, async {
            auth(raw)
        }));
        assert!(!project.contains_key(AUTHORIZATION));
        // a global tool keeps the token on the same hosts
        let trusted = runtime.block_on(crate::untrusted_hosts::with_tool_scope(true, async {
            (auth(raw), auth(contents))
        }));
        assert!(trusted.0.contains_key(AUTHORIZATION));
        assert!(trusted.1.contains_key(AUTHORIZATION));
        // and so do the forge backends, which ask for a repository's own URLs
        let forge = get_headers(contents, API_URL).unwrap();
        assert!(forge.contains_key(AUTHORIZATION));
        crate::untrusted_hosts::reset();
    });
}

/// `github.enterprise_hosts` names Enterprise Servers whose `/api/v3` URLs get
/// the token from any caller, such as an `http:` tool or a remote task file.
#[test]
fn test_enterprise_hosts_setting_extends_token_hosts() {
    let listed = vec!["GitHub.MyCompany.com".to_string()];
    let ok = |url: &str| may_send_token_with(&url::Url::parse(url).unwrap(), API_URL, &listed);
    assert!(ok("https://github.mycompany.com/api/v3/repos/o/r/releases"));
    assert!(ok("https://github.mycompany.com:8443/api/v3/repos/o/r"));
    // https only, /api/v3 only, and only the listed host.
    assert!(!ok("http://github.mycompany.com/api/v3/repos/o/r"));
    assert!(!ok(
        "https://github.mycompany.com/o/r/releases/download/v1/x"
    ));
    assert!(!ok("https://other.example.com/api/v3/repos/o/r"));
    assert!(!ok("https://github.mycompany.com.evil.example/api/v3/x"));
    // Without the setting, nothing changes.
    assert!(!may_send_token_with(
        &url::Url::parse("https://github.mycompany.com/api/v3/repos/o/r").unwrap(),
        API_URL,
        &[]
    ));
}

#[test]
fn settings_name_an_enterprise_server() {
    let hosts = vec!["GitHub.MyCompany.com".to_string()];
    let named = |server: &str, any_port, hosts: &[String], oauth: &str| {
        is_named_server(&url::Url::parse(server).unwrap(), any_port, hosts, oauth)
    };
    let server = "https://github.mycompany.com";
    assert!(named(server, false, &hosts, API_URL));
    assert!(named(
        "https://github.mycompany.com:8443",
        false,
        &hosts,
        API_URL
    ));
    // The same host with its root dot.
    assert!(named(
        "https://github.mycompany.com.",
        false,
        &hosts,
        API_URL
    ));
    assert!(!named("https://git.example.com", true, &hosts, API_URL));
    assert!(!named(server, true, &[], API_URL));

    let oauth = "https://github.mycompany.com/api/v3";
    assert!(named(server, false, &[], oauth));
    let other_port = "https://github.mycompany.com:8443";
    assert!(!named(other_port, false, &[], oauth));
    assert!(named(other_port, true, &[], oauth));
}

#[test]
fn a_token_for_a_host_names_all_its_ports() {
    let server = url::Url::parse("https://github.mycompany.com:8443").unwrap();
    for (name, expected) in [
        ("github.mycompany.com", true),
        ("GitHub.MyCompany.com", true),
        ("github.mycompany.com:8443", true),
        ("github.mycompany.com:9443", false),
        // The usual ports, written out, are not every port either.
        ("github.mycompany.com:80", false),
        ("github.mycompany.com:443", false),
        ("git.example.com", false),
    ] {
        assert_eq!(token_names_server(name, &server, false), expected, "{name}");
    }
    let server = url::Url::parse("https://[2001:db8::1]:8443").unwrap();
    assert!(token_names_server("[2001:db8::1]", &server, false));
    assert!(!token_names_server("[2001:db8::1]:443", &server, false));
    let server = url::Url::parse("https://github.mycompany.com").unwrap();
    assert!(token_names_server(
        "github.mycompany.com:443",
        &server,
        false
    ));
}

#[test]
fn test_get_headers_rejects_relative_url() {
    let err = get_headers("/repos/jdx/aube/releases", API_URL).unwrap_err();
    assert!(
        err.to_string()
            .contains("invalid request URL for GitHub auth headers"),
        "unexpected error: {err}"
    );
}

/// A private raw file is fetched with the token Git keeps for github.com, and
/// Git is asked about the server the request goes to: a raw URL on another
/// port is another server, and Git has no credential for it.
#[cfg(unix)]
#[test]
fn test_raw_content_asks_git_about_the_port_of_the_request() {
    use confique::Layer;

    struct SettingsGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
    }
    impl Drop for SettingsGuard {
        fn drop(&mut self) {
            crate::testing::reset_settings(None);
        }
    }
    let _settings = SettingsGuard {
        _lock: crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK),
    };
    with_github_token(|| {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("git-credentials");
        std::fs::write(&store, "https://alice:for-default-port@github.com\n").unwrap();
        let global = tmp.path().join("gitconfig");
        std::fs::write(
            &global,
            format!(
                "[credential]\n\thelper = store --file='{}'\n",
                store.display()
            ),
        )
        .unwrap();
        let mut env = crate::testing::EnvVarGuard::new();
        env.set("GIT_CONFIG_GLOBAL", &global);
        env.set("GIT_CONFIG_NOSYSTEM", "1");
        env.remove("GITHUB_TOKEN");
        let mut settings = mise_settings::SettingsPartial::empty();
        settings.github.use_git_credentials = Some(true);
        settings.github.gh_cli_tokens = Some(false);
        crate::testing::reset_settings(Some(settings));

        let auth = |url: &str| {
            get_headers(url, API_URL)
                .unwrap()
                .get(reqwest::header::AUTHORIZATION)
                .map(|v| v.to_str().unwrap().to_string())
        };
        assert_eq!(
            auth("https://raw.githubusercontent.com/owner/private/main/f").as_deref(),
            Some("Bearer for-default-port")
        );
        assert_eq!(
            auth("https://raw.githubusercontent.com:8443/owner/private/main/f"),
            None
        );
    });
}
