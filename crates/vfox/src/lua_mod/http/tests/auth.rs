use super::*;

#[test]
fn test_add_default_headers_uses_lazy_resolver() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let lua = Lua::new();

    let calls_inner = calls.clone();
    let resolver = lua
        .create_function(move |_, ()| {
            calls_inner.fetch_add(1, Ordering::SeqCst);
            Ok("ghp_lazy".to_string())
        })
        .unwrap();
    lua.set_named_registry_value("github_token_fn", resolver)
        .unwrap();

    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let headers = add_default_headers(
        &lua,
        "https://api.github.com/repos/neovim/neovim/releases",
        HeaderMap::default(),
    );

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
        Some("Bearer ghp_lazy")
    );

    // Non-GitHub-API URLs must not invoke the resolver.
    let _ = add_default_headers(&lua, "https://example.com/some/path", HeaderMap::default());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn test_add_default_headers_lazy_resolver_takes_precedence_over_string() {
    let lua = Lua::new();
    lua.set_named_registry_value("github_token", "ghp_string")
        .unwrap();
    let resolver = lua
        .create_function(|_, ()| Ok("ghp_lazy".to_string()))
        .unwrap();
    lua.set_named_registry_value("github_token_fn", resolver)
        .unwrap();

    let headers = add_default_headers(
        &lua,
        "https://api.github.com/repos/owner/repo",
        HeaderMap::default(),
    );

    assert_eq!(
        headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
        Some("Bearer ghp_lazy")
    );
}

#[test]
fn test_add_default_headers_falls_back_to_string_when_resolver_empty() {
    let lua = Lua::new();
    lua.set_named_registry_value("github_token", "ghp_string")
        .unwrap();
    let resolver = lua.create_function(|_, ()| Ok(String::new())).unwrap();
    lua.set_named_registry_value("github_token_fn", resolver)
        .unwrap();

    let headers = add_default_headers(
        &lua,
        "https://api.github.com/repos/owner/repo",
        HeaderMap::default(),
    );

    assert_eq!(
        headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
        Some("Bearer ghp_string")
    );
}

#[test]
fn test_add_default_headers_uses_registry_token() {
    let lua = Lua::new();
    lua.set_named_registry_value("github_token", " ghp_registry\n")
        .unwrap();

    let headers = add_default_headers(
        &lua,
        "https://api.github.com/repos/neovim/neovim/releases",
        HeaderMap::default(),
    );

    assert_eq!(
        headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
        Some("Bearer ghp_registry")
    );
    assert_eq!(
        headers
            .get("x-github-api-version")
            .and_then(|value| value.to_str().ok()),
        Some("2022-11-28")
    );
}

#[test]
fn test_add_default_headers_keeps_explicit_authorization() {
    let mut headers = HeaderMap::default();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer explicit"));

    let lua = Lua::new();
    let headers = add_default_headers(&lua, "https://api.github.com/repos/owner/repo", headers);

    assert_eq!(
        headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
        Some("Bearer explicit")
    );
}

#[test]
fn test_add_default_headers_skips_release_asset_hosts() {
    let lua = Lua::new();
    lua.set_named_registry_value("github_token", "ghp_registry")
        .unwrap();

    let headers = add_default_headers(
        &lua,
        "https://release-assets.githubusercontent.com/github-production-release-asset/1/file",
        HeaderMap::default(),
    );

    assert!(!headers.contains_key(AUTHORIZATION));
}

#[test]
fn test_add_default_headers_skips_github_release_download_url() {
    // Sending auth to github.com release downloads makes GitHub redirect
    // to objects.githubusercontent.com, which 401s once reqwest strips
    // Authorization on the cross-origin hop.
    let lua = Lua::new();
    lua.set_named_registry_value("github_token", "ghp_registry")
        .unwrap();

    let headers = add_default_headers(
        &lua,
        "https://github.com/JetBrains/kotlin/releases/download/v2.0.20/kotlin-compiler-2.0.20.zip",
        HeaderMap::default(),
    );

    assert!(!headers.contains_key(AUTHORIZATION));
}

#[test]
fn test_add_default_headers_skips_raw_githubusercontent() {
    let lua = Lua::new();
    lua.set_named_registry_value("github_token", "ghp_registry")
        .unwrap();

    let headers = add_default_headers(
        &lua,
        "https://raw.githubusercontent.com/owner/repo/main/file.txt",
        HeaderMap::default(),
    );

    assert!(!headers.contains_key(AUTHORIZATION));
    assert!(!headers.contains_key("x-github-api-version"));
}

#[test]
fn test_add_default_headers_sends_no_token_off_https_or_to_another_port() {
    let lua = Lua::new();
    lua.set_named_registry_value("github_token", "ghp_registry")
        .unwrap();

    for url in [
        "http://api.github.com/repos/owner/repo",
        "https://api.github.com:8443/repos/owner/repo",
        "http://api.octocorp.ghe.com/repos/owner/repo",
    ] {
        let headers = add_default_headers(&lua, url, HeaderMap::default());
        assert!(!headers.contains_key(AUTHORIZATION), "{url}");
        assert!(!headers.contains_key("x-github-api-version"), "{url}");
    }
    // The default port written out is the same origin.
    let headers = add_default_headers(
        &lua,
        "https://api.github.com:443/repos/owner/repo",
        HeaderMap::default(),
    );
    assert!(headers.contains_key(AUTHORIZATION));
}

#[test]
fn test_add_default_headers_attaches_to_ghe_api_host() {
    let lua = Lua::new();
    lua.set_named_registry_value("github_token", "ghe_token")
        .unwrap();

    let headers = add_default_headers(
        &lua,
        "https://api.octocorp.ghe.com/repos/owner/repo/releases",
        HeaderMap::default(),
    );

    assert_eq!(
        headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
        Some("Bearer ghe_token")
    );
    assert_eq!(
        headers
            .get("x-github-api-version")
            .and_then(|value| value.to_str().ok()),
        Some("2022-11-28")
    );
}

fn env_with_github_token(key: &str) -> Option<String> {
    (key == "GITHUB_TOKEN").then(|| " ghp_from_env\n".to_string())
}

/// Standalone vfox has no resolver, and reads the token variables itself.
#[test]
fn test_github_token_reads_the_environment_without_a_resolver() {
    let lua = Lua::new();

    assert_eq!(
        github_token_with_env(&lua, "api.github.com", &env_with_github_token).as_deref(),
        Some("ghp_from_env")
    );
    assert_eq!(
        github_token_with_env(&lua, "api.github.com", &|_| None),
        None
    );
}

/// mise's resolver has already read the token variables, and left out a
/// `GITHUB_TOKEN` that holds the OAuth token it exported for another GitHub
/// host. Its empty answer must not be replaced by reading the variable again.
#[test]
fn test_github_token_does_not_read_the_environment_past_a_resolver() {
    let lua = Lua::new();
    let resolver = lua.create_function(|_, ()| Ok(String::new())).unwrap();
    lua.set_named_registry_value("github_token_fn", resolver)
        .unwrap();

    assert_eq!(
        github_token_with_env(&lua, "api.github.com", &env_with_github_token),
        None
    );

    // The token the application configured is still used.
    lua.set_named_registry_value("github_token", "ghp_string")
        .unwrap();
    assert_eq!(
        github_token_with_env(&lua, "api.github.com", &env_with_github_token).as_deref(),
        Some("ghp_string")
    );
}

/// The resolver is asked about the host of the request, so the application can
/// keep a github.com token away from an Enterprise Cloud tenant's API.
#[test]
fn test_add_default_headers_resolves_the_token_for_the_request_host() {
    let lua = Lua::new();
    let resolver = lua
        .create_function(|_, host: String| {
            Ok(match host.as_str() {
                "api.github.com" => "ghp_github_com".to_string(),
                "api.octocorp.ghe.com" => "ghp_octocorp".to_string(),
                _ => String::new(),
            })
        })
        .unwrap();
    lua.set_named_registry_value("github_token_fn", resolver)
        .unwrap();
    let authorization = |url: &str| {
        add_default_headers(&lua, url, HeaderMap::default())
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    };

    assert_eq!(
        authorization("https://api.github.com/repos/owner/repo").as_deref(),
        Some("Bearer ghp_github_com")
    );
    assert_eq!(
        authorization("https://api.octocorp.ghe.com/repos/owner/repo").as_deref(),
        Some("Bearer ghp_octocorp")
    );
    // No token for this tenant: the github.com token is not sent in its place.
    assert_eq!(
        authorization("https://api.othercorp.ghe.com/repos/owner/repo"),
        None
    );
}
