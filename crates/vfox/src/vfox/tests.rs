use super::*;
use std::sync::Mutex;

#[test]
fn slsa_detection_requires_signer_fields() {
    let attestation = PreInstallAttestation {
        github_owner: None,
        github_repo: None,
        github_signer_workflow: None,
        cosign_sig_or_bundle_path: None,
        cosign_public_key_path: None,
        cosign_certificate_identity: None,
        cosign_certificate_identity_regexp: None,
        cosign_certificate_oidc_issuer: None,
        slsa_provenance_path: Some(PathBuf::from("provenance.intoto.jsonl")),
        slsa_min_level: None,
        slsa_signer_identity: None,
        slsa_signer_issuer: None,
        slsa_source_repository: None,
        slsa_source_tag: None,
    };
    assert!(attestation_to_verified(attestation).is_none());
}

impl Vfox {
    pub fn test() -> Self {
        Self {
            runtime_version: "1.0.0".to_string(),
            plugin_dir: PathBuf::from("plugins"),
            cache_dir: PathBuf::from("test/cache"),
            download_dir: PathBuf::from("test/downloads"),
            install_dir: PathBuf::from("test/installs"),
            skip_verification: false,
            locked_checksum: None,
            locked_url: None,
            locked_without_url: false,
            cmd_env: None,
            hook_dependencies: None,
            detach_cmds: false,
            cmd_time_limit: None,
            default_inline_shell: None,
            raw_stdio: false,
            terminal_lock: None,
            github_token: None,
            github_token_resolver: None,
            runtime_env_type: None,
            tool_lookup: None,
            url_rewriter: None,
            http_headers_resolver: None,
            download_progress: None,
            log_tx: None,
            log_handler: None,
        }
    }
}

/// Canonical single-block test vectors for the ASCII string `abc`: SHA-1 from FIPS 180-1,
/// MD5 from RFC 1321 appendix A.5.
const ABC: &[u8] = b"abc";
const ABC_SHA1: &str = "a9993e364706816aba3e25717850c26c9cd0d89d";
const ABC_MD5: &str = "900150983cd24fb0d6963f7d28e17f72";

#[test]
fn log_handler_receives_messages() {
    let messages = Arc::new(Mutex::new(Vec::new()));
    let received = Arc::clone(&messages);
    let mut vfox = Vfox::test();
    vfox.set_log_handler(move |message| received.lock().unwrap().push(message));

    vfox.log_emit("download tool.tar.gz".to_string());

    assert_eq!(
        *messages.lock().unwrap(),
        vec!["download tool.tar.gz".to_string()]
    );
}

fn pre_install_with(sha1: Option<&str>, md5: Option<&str>) -> PreInstall {
    PreInstall {
        version: "1.0.0".to_string(),
        url: None,
        note: None,
        sha256: None,
        md5: md5.map(str::to_string),
        sha1: sha1.map(str::to_string),
        sha512: None,
        attestation: None,
        headers: None,
    }
}

fn verify_abc(pre_install: PreInstall) -> Result<()> {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("artifact.bin");
    std::fs::write(&file, ABC).unwrap();
    let vfox = Vfox::test();
    vfox.verify_checksums(&pre_install, &file)
}

#[test]
fn url_rewriter_defaults_to_noop_and_can_be_set() {
    let mut vfox = Vfox::test();
    let original = Url::parse("https://upstream.example/tool.tar.gz").unwrap();
    let mut url = original.clone();
    vfox.rewrite_url(&mut url);
    assert_eq!(url, original);

    vfox.set_url_rewriter(|url| {
        url.set_host(Some("mirror.example")).unwrap();
    });
    vfox.rewrite_url(&mut url);
    assert_eq!(url.as_str(), "https://mirror.example/tool.tar.gz");
}

/// Both of these arms used to be `unimplemented!()`, so a plugin returning either checksum
/// aborted the process — reported as `task N panicked with message "not implemented: sha1"`
/// in #5283.
#[test]
fn verify_accepts_sha1_and_md5_checksums() {
    verify_abc(pre_install_with(Some(ABC_SHA1), Some(ABC_MD5))).unwrap();
    // upstream checksum files are not consistent about case
    verify_abc(pre_install_with(Some(&ABC_SHA1.to_uppercase()), None)).unwrap();
}

#[test]
fn verify_rejects_a_mismatched_sha1() {
    let err = verify_abc(pre_install_with(Some(&"0".repeat(40)), None))
        .unwrap_err()
        .to_string();
    assert!(err.contains("Checksum mismatch"), "{err}");
    assert!(err.contains(&format!("sha1:{ABC_SHA1}")), "{err}");
}

#[test]
fn verify_rejects_a_mismatched_md5() {
    let err = verify_abc(pre_install_with(None, Some(&"0".repeat(32))))
        .unwrap_err()
        .to_string();
    assert!(err.contains("Checksum mismatch"), "{err}");
    assert!(err.contains(&format!("md5:{ABC_MD5}")), "{err}");
}

#[tokio::test]
async fn test_env_keys() {
    let vfox = Vfox::test();
    // dummy plugin already exists in plugins/dummy, no need to install
    let keys = vfox
        .env_keys(
            "dummy",
            "1.0.0",
            serde_json::Value::Object(Default::default()),
        )
        .await
        .unwrap();
    // Asserted rather than snapshotted: the dummy plugin reports the install dir itself on
    // Windows and its `bin` subdirectory elsewhere (see test_env_keys_for_install_dir), and
    // the separators differ too, so one snapshot cannot describe both.
    // The hook gets the install directory as an absolute path.
    let install_dir = std::path::absolute(vfox.install_dir.join("dummy").join("1.0.0")).unwrap();
    let expected = if cfg!(windows) {
        install_dir
    } else {
        install_dir.join("bin")
    };
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].key, "PATH");
    assert_eq!(keys[0].value, expected.to_string_lossy().into_owned());
}

#[tokio::test]
async fn test_env_keys_for_install_dir() {
    let vfox = Vfox::test();
    let install_dir = PathBuf::from("custom/installs/dummy/1.0.0");
    let keys = vfox
        .env_keys_for_install_dir(
            "dummy",
            "1.0.0",
            &install_dir,
            serde_json::Value::Object(Default::default()),
        )
        .await
        .unwrap();
    let install_dir = std::path::absolute(install_dir).unwrap();
    let expected = if cfg!(windows) {
        install_dir
    } else {
        install_dir.join("bin")
    };
    assert_eq!(keys[0].value, expected.to_string_lossy().into_owned());
}

#[test]
fn test_download_path_for_uses_download_dir() {
    let url = Url::parse("https://example.com/releases/tool.tar.gz").unwrap();
    let download_dir = PathBuf::from("custom/downloads/vfox-dummy/1.0.0");
    let path = Vfox::download_path_for(&download_dir, "dummy", "1.0.0", &url).unwrap();
    assert_eq!(
        path,
        PathBuf::from("custom/downloads/vfox-dummy/1.0.0/dummy-1.0.0/tool.tar.gz")
    );
}

#[tokio::test]
async fn test_download_resolves_headers_after_url_rewrite() {
    use reqwest::header::{AUTHORIZATION, HeaderValue};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/mirror/tool.tar.gz"))
        .and(header("Authorization", "Basic bWlycm9yOnNlY3JldA=="))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"artifact"))
        .expect(1)
        .mount(&server)
        .await;

    let temp = TempDir::new().unwrap();
    let plugin_dir = temp.path().join("dummy");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    let plugin = Plugin::from_dir(&plugin_dir).unwrap();
    let mut vfox = Vfox::test();
    let mirror_url = Url::parse(&format!("{}/mirror/tool.tar.gz", server.uri())).unwrap();
    vfox.set_url_rewriter({
        let mirror_url = mirror_url.clone();
        move |url| *url = mirror_url.clone()
    });
    vfox.set_http_headers_resolver(move |url, named| {
        assert_eq!(url, &mirror_url);
        assert_eq!(named.as_str(), "https://upstream.invalid/tool.tar.gz");
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Basic bWlycm9yOnNlY3JldA=="),
        );
        headers
    });

    let original_url = Url::parse("https://upstream.invalid/tool.tar.gz").unwrap();
    let downloaded = vfox
        .download(&original_url, &plugin, "1.0.0", temp.path(), None)
        .await
        .unwrap();
    assert_eq!(std::fs::read(downloaded).unwrap(), b"artifact");
}

#[tokio::test]
async fn test_install_plugin() {
    let vfox = Vfox::test();
    // dummy plugin already exists in plugins/dummy, just verify it's there
    assert!(vfox.plugin_dir.join("dummy").exists());
    let plugin = Plugin::from_dir(&vfox.plugin_dir.join("dummy")).unwrap();
    assert_eq!(plugin.name, "dummy");
}

#[tokio::test]
async fn test_install() {
    let vfox = Vfox::test();
    let install_dir = vfox.install_dir.join("dummy").join("1.0.0");
    // dummy plugin already exists in plugins/dummy
    vfox.install("dummy", "1.0.0", &install_dir).await.unwrap();
    // dummy plugin doesn't actually install binaries, so we just check the directory
    assert!(vfox.install_dir.join("dummy").join("1.0.0").exists());
    assert_eq!(
        file::read_to_string(vfox.install_dir.join("dummy").join("1.0.0").join("VERSION")).unwrap(),
        "1.0.0"
    );
    vfox.uninstall("dummy", "1.0.0").unwrap();
    assert!(!vfox.install_dir.join("dummy").join("1.0.0").exists());
    file::remove_dir_all(vfox.install_dir).unwrap();
    file::remove_dir_all(vfox.download_dir).unwrap();
}

#[tokio::test]
async fn test_github_token_resolver_not_called_for_local_hooks() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // env_keys and pre_uninstall on the dummy plugin do no network I/O,
    // so a lazy GitHub token resolver registered on Vfox must not be
    // invoked. This is the regression check for
    // https://github.com/jdx/mise/discussions/9797 — `mise hook-env` and
    // friends must not spawn `github.credential_command`.
    let temp_dir = tempfile::tempdir().unwrap();
    let mut vfox = Vfox::test();
    vfox.install_dir = temp_dir.path().join("installs");
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_inner = calls.clone();
    vfox.github_token_resolver = Some(Arc::new(move |_host: &str| {
        calls_inner.fetch_add(1, Ordering::SeqCst);
        None
    }));

    vfox.env_keys(
        "dummy",
        "1.0.0",
        serde_json::Value::Object(Default::default()),
    )
    .await
    .unwrap();

    let install_dir = vfox.install_dir.join("dummy").join("1.0.0");
    std::fs::create_dir_all(&install_dir).unwrap();
    vfox.pre_uninstall("dummy", "1.0.0", &install_dir)
        .await
        .unwrap();

    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn test_pre_uninstall() {
    let temp_dir = tempfile::tempdir().unwrap();
    let mut vfox = Vfox::test();
    vfox.install_dir = temp_dir.path().join("installs");
    let install_dir = vfox.install_dir.join("dummy").join("1.0.0");
    std::fs::create_dir_all(&install_dir).unwrap();

    vfox.pre_uninstall("dummy", "1.0.0", &install_dir)
        .await
        .unwrap();

    let marker = std::fs::read_to_string(install_dir.join("pre_uninstall_marker")).unwrap();
    assert_eq!(
        marker,
        format!(
            "dummy:1.0.0:{}",
            install_dir.to_string_lossy().replace('\\', "/")
        )
    );
}

#[tokio::test]
#[ignore] // disable for now
async fn test_install_cmake() {
    let vfox = Vfox::test();
    vfox.install_plugin("cmake").unwrap();
    let install_dir = vfox.install_dir.join("cmake").join("3.21.0");
    vfox.install("cmake", "3.21.0", &install_dir).await.unwrap();
    if cfg!(target_os = "linux") {
        assert!(
            vfox.install_dir
                .join("cmake")
                .join("3.21.0")
                .join("bin")
                .join("cmake")
                .exists()
        );
    } else if cfg!(target_os = "macos") {
        assert!(
            vfox.install_dir
                .join("cmake")
                .join("3.21.0")
                .join("CMake.app")
                .join("Contents")
                .join("bin")
                .join("cmake")
                .exists()
        );
    } else if cfg!(target_os = "windows") {
        assert!(
            vfox.install_dir
                .join("cmake")
                .join("3.21.0")
                .join("bin")
                .join("cmake.exe")
                .exists()
        );
    }
    vfox.uninstall_plugin("cmake").unwrap();
    assert!(!vfox.plugin_dir.join("cmake").exists());
    vfox.uninstall("cmake", "3.21.0").unwrap();
    assert!(!vfox.install_dir.join("cmake").join("3.21.0").exists());
    file::remove_dir_all(vfox.plugin_dir.join("cmake")).unwrap();
    file::remove_dir_all(vfox.install_dir).unwrap();
    file::remove_dir_all(vfox.download_dir).unwrap();
}

#[tokio::test]
async fn test_metadata() {
    let vfox = Vfox::test();
    // dummy plugin already exists in plugins/dummy
    let metadata = vfox.metadata("dummy").await.unwrap();
    let out = format!("{metadata:?}");
    assert_snapshot!(out);
}

#[cfg(unix)]
#[tokio::test]
async fn test_backend_list_versions_with_cmd_env() {
    let mut vfox = Vfox::test();
    let mut env = IndexMap::new();
    env.insert("MY_TEST_VAR".to_string(), "hello".to_string());
    env.insert(
        "PATH".to_string(),
        std::env::var("PATH").unwrap_or_default(),
    );
    vfox.cmd_env = Some(env);

    let versions = vfox
        .backend_list_versions("dummy-backend", "test-tool", IndexMap::new())
        .await
        .unwrap();
    assert_eq!(
        versions.into_iter().map(|v| v.version).collect::<Vec<_>>(),
        vec!["hello".to_string()]
    );
}

#[tokio::test]
async fn test_backend_list_versions_without_cmd_env() {
    let vfox = Vfox::test();
    let versions = vfox
        .backend_list_versions("dummy-backend", "test-tool", IndexMap::new())
        .await
        .unwrap();
    assert_eq!(
        versions.into_iter().map(|v| v.version).collect::<Vec<_>>(),
        vec!["fallback".to_string()]
    );
}

#[tokio::test]
async fn test_backend_search_tools() {
    let vfox = Vfox::test();
    let tools = vfox
        .backend_search_tools("dummy-backend", "dem".into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        tools,
        vec![BackendTool {
            name: "search-dem".into(),
            description: Some("A dynamically discovered tool".into()),
        }]
    );
}

#[tokio::test]
async fn test_backend_list_tools() {
    let vfox = Vfox::test();
    let tools = vfox
        .backend_list_tools("dummy-backend")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tools[0].name, "demo");
}

#[tokio::test]
async fn test_backend_search_tools_is_optional() {
    let vfox = Vfox::test();
    assert_eq!(
        vfox.backend_search_tools("dummy", "dem".into())
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn test_backend_list_tools_is_optional() {
    let vfox = Vfox::test();
    assert_eq!(vfox.backend_list_tools("dummy").await.unwrap(), None);
}

#[tokio::test]
async fn test_download_sends_plugin_headers_and_drops_them_cross_origin() {
    use reqwest::header::HeaderValue;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let storage = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/signed"))
        .respond_with(|req: &Request| {
            assert!(!req.headers.contains_key("authorization"));
            ResponseTemplate::new(200).set_body_bytes(b"artifact")
        })
        .expect(1)
        .mount(&storage)
        .await;

    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/asset"))
        .and(header("Authorization", "Bearer secret"))
        .and(header("Accept", "application/octet-stream"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("{}/signed", storage.uri()).as_str()),
        )
        .expect(1)
        .mount(&api)
        .await;

    let temp = TempDir::new().unwrap();
    let plugin_dir = temp.path().join("dummy");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    let plugin = Plugin::from_dir(&plugin_dir).unwrap();
    let vfox = Vfox::test();
    let mut headers = HeaderMap::new();
    headers.insert("authorization", HeaderValue::from_static("Bearer secret"));
    headers.insert(
        "accept",
        HeaderValue::from_static("application/octet-stream"),
    );
    let url = Url::parse(&format!("{}/asset", api.uri())).unwrap();
    let downloaded = vfox
        .download(&url, &plugin, "1.0.0", temp.path(), Some(&headers))
        .await
        .unwrap();
    assert_eq!(std::fs::read(downloaded).unwrap(), b"artifact");
}

#[tokio::test]
async fn test_download_plugin_headers_not_sent_to_rewritten_mirror() {
    use reqwest::header::HeaderValue;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let mirror = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tool.tar.gz"))
        .respond_with(|req: &Request| {
            assert!(!req.headers.contains_key("authorization"));
            ResponseTemplate::new(200).set_body_bytes(b"artifact")
        })
        .expect(1)
        .mount(&mirror)
        .await;

    let temp = TempDir::new().unwrap();
    let plugin_dir = temp.path().join("dummy");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    let plugin = Plugin::from_dir(&plugin_dir).unwrap();
    let mut vfox = Vfox::test();
    let mirror_url = Url::parse(&format!("{}/tool.tar.gz", mirror.uri())).unwrap();
    vfox.set_url_rewriter(move |url| *url = mirror_url.clone());
    let mut headers = HeaderMap::new();
    headers.insert("authorization", HeaderValue::from_static("Bearer secret"));
    let url = Url::parse("https://upstream.invalid/tool.tar.gz").unwrap();
    vfox.download(&url, &plugin, "1.0.0", temp.path(), Some(&headers))
        .await
        .unwrap();
}

#[tokio::test]
async fn test_download_keeps_mirror_login_on_same_origin_redirects_only() {
    use reqwest::header::{AUTHORIZATION, HeaderValue};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let storage = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/signed"))
        .respond_with(|req: &Request| {
            assert!(!req.headers.contains_key("authorization"));
            ResponseTemplate::new(200).set_body_bytes(b"artifact")
        })
        .expect(1)
        .mount(&storage)
        .await;

    let mirror = MockServer::start().await;
    let mirror_base = Url::parse(&mirror.uri()).unwrap();
    // "user:pass", the login written in the mirror URL.
    let explicit = "Basic dXNlcjpwYXNz";
    Mock::given(method("GET"))
        .and(path("/tool.tar.gz"))
        .respond_with(move |req: &Request| {
            assert_eq!(req.headers.get("authorization").unwrap(), explicit);
            ResponseTemplate::new(302)
                .insert_header("Location", mirror_base.join("/moved").unwrap().as_str())
        })
        .expect(1)
        .mount(&mirror)
        .await;
    let storage_url = format!("{}/signed", storage.uri());
    Mock::given(method("GET"))
        .and(path("/moved"))
        .respond_with(move |req: &Request| {
            let values: Vec<_> = req.headers.get_all("authorization").iter().collect();
            assert_eq!(values, [explicit]);
            ResponseTemplate::new(302).insert_header("Location", storage_url.as_str())
        })
        .expect(1)
        .mount(&mirror)
        .await;

    let temp = TempDir::new().unwrap();
    let plugin_dir = temp.path().join("dummy");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    let plugin = Plugin::from_dir(&plugin_dir).unwrap();
    let mut vfox = Vfox::test();
    let mut mirror_url = Url::parse(&format!("{}/tool.tar.gz", mirror.uri())).unwrap();
    mirror_url.set_username("user").unwrap();
    mirror_url.set_password(Some("pass")).unwrap();
    let mirror_origin = mirror_url.origin();
    vfox.set_url_rewriter(move |url| *url = mirror_url.clone());
    // Like netrc, the resolver has another login for the mirror's host and
    // steps aside for a URL that carries a password.
    vfox.set_http_headers_resolver(move |url, _| {
        let mut headers = HeaderMap::new();
        if url.origin() == mirror_origin && url.password().is_none() {
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_static("Basic bmV0cmM6eA=="),
            );
        }
        headers
    });
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer plugin"));
    let url = Url::parse("https://upstream.invalid/tool.tar.gz").unwrap();
    let downloaded = vfox
        .download(&url, &plugin, "1.0.0", temp.path(), Some(&headers))
        .await
        .unwrap();
    assert_eq!(std::fs::read(downloaded).unwrap(), b"artifact");
}

#[tokio::test]
async fn test_download_redirect_loop_is_an_error() {
    use reqwest::header::HeaderValue;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", "/again"))
        .mount(&server)
        .await;

    let temp = TempDir::new().unwrap();
    let plugin_dir = temp.path().join("dummy");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    let plugin = Plugin::from_dir(&plugin_dir).unwrap();
    let vfox = Vfox::test();
    let mut headers = HeaderMap::new();
    headers.insert("authorization", HeaderValue::from_static("Bearer secret"));
    let url = Url::parse(&format!("{}/loop", server.uri())).unwrap();
    let err = vfox
        .download(&url, &plugin, "1.0.0", temp.path(), Some(&headers))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("too many redirects"), "{err}");
}

#[tokio::test]
async fn test_download_plugin_authorization_replaces_resolver_authorization() {
    use reqwest::header::{AUTHORIZATION, HeaderValue};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tool.tar.gz"))
        .respond_with(|req: &Request| {
            let values: Vec<_> = req.headers.get_all("authorization").iter().collect();
            assert_eq!(values.len(), 1);
            assert_eq!(values[0], "Bearer plugin");
            ResponseTemplate::new(200).set_body_bytes(b"artifact")
        })
        .expect(1)
        .mount(&server)
        .await;

    let temp = TempDir::new().unwrap();
    let plugin_dir = temp.path().join("dummy");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    let plugin = Plugin::from_dir(&plugin_dir).unwrap();
    let mut vfox = Vfox::test();
    vfox.set_http_headers_resolver(|_, _| {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Basic bmV0cmM6eA=="),
        );
        headers
    });
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer plugin"));
    let url = Url::parse(&format!("{}/tool.tar.gz", server.uri())).unwrap();
    vfox.download(&url, &plugin, "1.0.0", temp.path(), Some(&headers))
        .await
        .unwrap();
}

#[tokio::test]
async fn get_sdk_exposes_a_cache_dir_under_the_vfox_cache() {
    let dir = tempfile::tempdir().unwrap();
    let mut vfox = Vfox::test();
    vfox.cache_dir = dir.path().to_path_buf();

    let plugin = vfox.get_sdk("dummy").unwrap();
    let seen: Option<String> = plugin
        .eval_async(mlua::chunk! { return RUNTIME.cacheDirPath })
        .await
        .unwrap();

    let expected = dir.path().join("plugins").join("dummy");
    assert_eq!(seen, Some(expected.to_string_lossy().to_string()));
    assert!(expected.is_dir());
}

#[tokio::test]
async fn cache_dir_is_nil_when_it_cannot_be_created() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, "").unwrap();
    let mut vfox = Vfox::test();
    vfox.cache_dir = blocker;

    let plugin = vfox.get_sdk("dummy").unwrap();
    let seen: Option<String> = plugin
        .eval_async(mlua::chunk! { return RUNTIME.cacheDirPath })
        .await
        .unwrap();

    assert_eq!(seen, None);
}

#[test]
fn usable_cache_dir_path_is_none_when_it_cannot_be_created() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, "").unwrap();
    let mut vfox = Vfox::test();
    vfox.cache_dir = blocker;
    assert_eq!(vfox.get_sdk("dummy").unwrap().usable_cache_dir_path(), None);

    vfox.cache_dir = dir.path().join("ok");
    let plugin = vfox.get_sdk("dummy").unwrap();
    assert_eq!(
        plugin.usable_cache_dir_path(),
        Some(dir.path().join("ok/plugins/dummy"))
    );
}

#[test]
fn path_like_plugin_names_get_no_cache_dir() {
    let vfox = Vfox::test();
    for name in ["..", ".", "a/b"] {
        let mut plugin = Plugin::from_dir(Path::new("plugins/dummy")).unwrap();
        plugin.name = name.to_string();
        vfox.configure_plugin(&mut plugin);
        assert_eq!(plugin.cache_dir_path, None, "{name}");
    }
}

#[test]
fn empty_cache_root_gets_no_plugin_cache_dir() {
    let mut vfox = Vfox::test();
    vfox.cache_dir = PathBuf::new();
    let mut plugin = Plugin::from_dir(Path::new("plugins/dummy")).unwrap();
    vfox.configure_plugin(&mut plugin);
    assert_eq!(plugin.cache_dir_path, None);
}

#[tokio::test]
async fn test_download_to_sends_plugin_headers() {
    use reqwest::header::HeaderValue;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/artifact.zip"))
        .and(header("Authorization", "Bearer secret"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"artifact"))
        .expect(1)
        .mount(&server)
        .await;

    let temp = TempDir::new().unwrap();
    let dest = temp.path().join("artifact");
    let mut headers = HeaderMap::new();
    headers.insert("authorization", HeaderValue::from_static("Bearer secret"));
    let url = Url::parse(&format!("{}/artifact.zip", server.uri())).unwrap();
    Vfox::test()
        .download_to(&url, &dest, Some(&headers))
        .await
        .unwrap();
    assert_eq!(std::fs::read(dest).unwrap(), b"artifact");
}

#[tokio::test]
async fn test_download_to_reports_progress() {
    use std::sync::Mutex;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/artifact.zip"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"artifact"))
        .mount(&server)
        .await;

    let temp = TempDir::new().unwrap();
    let dest = temp.path().join("artifact");
    let url = Url::parse(&format!("{}/artifact.zip", server.uri())).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut vfox = Vfox::test();
    vfox.set_download_progress({
        let seen = seen.clone();
        move |written, total| seen.lock().unwrap().push((written, total))
    });
    vfox.download_to(&url, &dest, None).await.unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.first(), Some(&(0, Some(8))));
    assert_eq!(seen.last(), Some(&(8, Some(8))));
}

/// A plugin whose `Available` reports, as versions, the directories its
/// `io.popen`, `os.execute` and `cmd.exec` children start in, and whether
/// `GIT_DIR` reaches them.
#[cfg(unix)]
fn cwd_probe_plugin(plugins: &Path) {
    let dir = plugins.join("cwd-probe");
    std::fs::create_dir_all(dir.join("hooks")).unwrap();
    std::fs::write(
        dir.join("metadata.lua"),
        r#"PLUGIN = {}
PLUGIN.name = "cwd-probe"
PLUGIN.version = "0.1.0"
PLUGIN.minRuntimeVersion = "0.3.0"
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("hooks/available.lua"),
        r#"function PLUGIN:Available(ctx)
    local cmd = require("cmd")
    local handle = io.popen("pwd")
    local popen_cwd = handle:read("*l")
    handle:close()
    local out = os.tmpname()
    os.execute("pwd > '" .. out .. "'")
    local f = io.open(out)
    local execute_cwd = f:read("*l")
    f:close()
    os.remove(out)
    local exec_cwd = cmd.exec("pwd"):gsub("%s+$", "")
    local git_dir = cmd.exec("echo \"git_dir=${GIT_DIR-unset}\""):gsub("%s+$", "")
    return {
        { version = popen_cwd },
        { version = execute_cwd },
        { version = exec_cwd },
        { version = git_dir },
    }
end
"#,
    )
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn listing_versions_runs_hook_commands_outside_the_working_directory() {
    let plugins = tempfile::tempdir().unwrap();
    cwd_probe_plugin(plugins.path());
    let mut vfox = Vfox::test();
    vfox.plugin_dir = plugins.path().to_path_buf();
    let mut env = IndexMap::new();
    env.insert(
        "PATH".to_string(),
        std::env::var("PATH").unwrap_or_default(),
    );
    env.insert("GIT_DIR".to_string(), "/project/.git".to_string());
    vfox.cmd_env = Some(env);

    let versions: Vec<String> = vfox
        .list_available_versions("cwd-probe")
        .await
        .unwrap()
        .into_iter()
        .map(|v| v.version)
        .collect();

    let home = homedir::my_home().unwrap().unwrap().canonicalize().unwrap();
    let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
    assert_ne!(home, cwd, "the test must run outside the home directory");
    for seen in &versions[..3] {
        assert_eq!(
            Path::new(seen).canonicalize().unwrap(),
            home,
            "{versions:?}"
        );
    }
    assert_eq!(versions[3], "git_dir=unset");
}

#[cfg(unix)]
#[tokio::test]
async fn env_hooks_still_run_in_the_working_directory() {
    let plugins = tempfile::tempdir().unwrap();
    cwd_probe_plugin(plugins.path());
    let mut vfox = Vfox::test();
    vfox.plugin_dir = plugins.path().to_path_buf();

    let plugin = vfox.get_sdk_with_env("cwd-probe").unwrap();
    let seen: String = plugin
        .eval_async(mlua::chunk! {
            local handle = io.popen("pwd")
            local cwd = handle:read("*l")
            handle:close()
            return cwd
        })
        .await
        .unwrap();
    assert_eq!(
        Path::new(&seen).canonicalize().unwrap(),
        std::env::current_dir().unwrap().canonicalize().unwrap()
    );
}

/// A plugin whose install-related hooks report the paths mise handed them.
#[cfg(unix)]
fn path_probe_plugin(plugins: &Path) {
    let dir = plugins.join("path-probe");
    std::fs::create_dir_all(dir.join("hooks")).unwrap();
    std::fs::write(
        dir.join("metadata.lua"),
        r#"PLUGIN = {}
PLUGIN.name = "path-probe"
PLUGIN.version = "0.1.0"
PLUGIN.minRuntimeVersion = "0.3.0"
"#,
    )
    .unwrap();
    for (hook, function) in [
        ("backend_install", "BackendInstall"),
        ("backend_uninstall", "BackendUninstall"),
    ] {
        std::fs::write(
            dir.join(format!("hooks/{hook}.lua")),
            format!(
                "function PLUGIN:{function}(ctx)\n    error(\"paths=\" .. ctx.install_path .. \",\" .. ctx.download_path)\nend\n"
            ),
        )
        .unwrap();
    }
    std::fs::write(
        dir.join("hooks/mise_install_satisfied.lua"),
        "function PLUGIN:MiseInstallSatisfied(ctx)\n    return { satisfied = false, reason = ctx.path }\nend\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("hooks/env_keys.lua"),
        "function PLUGIN:EnvKeys(ctx)\n    return { { key = \"SEEN\", value = ctx.path } }\nend\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("hooks/backend_exec_env.lua"),
        "function PLUGIN:BackendExecEnv(ctx)\n    return { env_vars = { { key = \"SEEN\", value = ctx.install_path } } }\nend\n",
    )
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn install_hooks_get_absolute_paths() {
    let plugins = tempfile::tempdir().unwrap();
    path_probe_plugin(plugins.path());
    let mut vfox = Vfox::test();
    vfox.plugin_dir = plugins.path().to_path_buf();
    let cwd = std::env::current_dir().unwrap();
    let expected = format!(
        "paths={},{}",
        cwd.join("rel/install").display(),
        cwd.join("rel/download").display()
    );

    let install = vfox
        .backend_install(
            "path-probe",
            "tool",
            "1.0.0",
            PathBuf::from("rel/install"),
            PathBuf::from("rel/download"),
            IndexMap::new(),
        )
        .await
        .unwrap_err();
    assert!(format!("{install:?}").contains(&expected), "{install:?}");

    let uninstall = vfox
        .backend_uninstall(
            "path-probe",
            "tool",
            "1.0.0",
            PathBuf::from("rel/install"),
            PathBuf::from("rel/download"),
            IndexMap::new(),
        )
        .await
        .unwrap_err();
    assert!(
        format!("{uninstall:?}").contains(&expected),
        "{uninstall:?}"
    );

    let satisfied = vfox
        .mise_install_satisfied(
            "path-probe",
            "1.0.0",
            "rel/install",
            IndexMap::<String, String>::new(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        satisfied.reason.as_deref(),
        cwd.join("rel/install").to_str()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn env_hooks_get_absolute_paths() {
    let plugins = tempfile::tempdir().unwrap();
    path_probe_plugin(plugins.path());
    let mut vfox = Vfox::test();
    vfox.plugin_dir = plugins.path().to_path_buf();
    vfox.detach_cmds = true;
    let expected = std::env::current_dir().unwrap().join("rel/install");
    let seen = |keys: Vec<crate::hooks::env_keys::EnvKey>| {
        keys.into_iter()
            .find(|key| key.key == "SEEN")
            .map(|key| PathBuf::from(key.value))
    };

    let env_keys = vfox
        .env_keys_for_install_dir(
            "path-probe",
            "1.0.0",
            "rel/install",
            IndexMap::<String, String>::new(),
        )
        .await
        .unwrap();
    assert_eq!(seen(env_keys), Some(expected.clone()));

    let exec_env = vfox
        .backend_exec_env(
            "path-probe",
            "tool",
            "1.0.0",
            PathBuf::from("rel/install"),
            IndexMap::new(),
        )
        .await
        .unwrap();
    assert_eq!(seen(exec_env), Some(expected));
}

/// A plugin whose PreInstall returns the `url` option as its URL, and no URL
/// without one.
fn locked_url_probe_plugin(plugins: &Path) {
    let dir = plugins.join("locked-url-probe");
    std::fs::create_dir_all(dir.join("hooks")).unwrap();
    std::fs::write(
        dir.join("metadata.lua"),
        "PLUGIN = {}\nPLUGIN.name = \"locked-url-probe\"\nPLUGIN.version = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("hooks/pre_install.lua"),
        "function PLUGIN:PreInstall(ctx)\n    if ctx.options.url then\n        return { version = ctx.version, url = ctx.options.url }\n    end\n    return { version = ctx.version }\nend\n",
    )
    .unwrap();
}

async fn install_locked_url_probe(options: IndexMap<String, toml::Value>) -> Result<InstallResult> {
    let plugins = tempfile::tempdir().unwrap();
    let installs = tempfile::tempdir().unwrap();
    locked_url_probe_plugin(plugins.path());
    let mut vfox = Vfox::test();
    vfox.plugin_dir = plugins.path().to_path_buf();
    vfox.locked_without_url = true;
    vfox.install_with_download_dir_and_options(
        "locked-url-probe",
        "1.0.0",
        installs.path().join("install"),
        installs.path().join("download"),
        options,
    )
    .await
}

#[tokio::test]
async fn locked_without_url_installs_a_plugin_that_downloads_nothing() {
    install_locked_url_probe(IndexMap::new()).await.unwrap();
}

#[tokio::test]
async fn locked_without_url_refuses_a_plugin_that_returns_a_url() {
    // Nothing listens on port 1, so a download attempt would fail with another error.
    let err = install_locked_url_probe(IndexMap::from([(
        "url".to_string(),
        toml::Value::String("http://127.0.0.1:1/tool.tar.gz".to_string()),
    )]))
    .await
    .unwrap_err();
    assert!(err.to_string().contains("No lockfile URL found"), "{err}");
}

/// Installs a version whose lockfile pins the bytes `locked` at `locked_url`,
/// while the plugin names `/new.txt` on `plugin_server` with an `x-token` header
/// and a login. `attestation` is the Lua table it returns, or `nil`.
async fn install_moved(
    locked_url: String,
    plugin_server: &wiremock::MockServer,
    locked: &str,
    attestation: &str,
) -> Result<InstallResult> {
    let plugins = tempfile::tempdir().unwrap();
    let installs = tempfile::tempdir().unwrap();
    let dir = plugins.path().join("moved-probe");
    std::fs::create_dir_all(dir.join("hooks")).unwrap();
    std::fs::write(
        dir.join("metadata.lua"),
        "PLUGIN = {}\nPLUGIN.name = \"moved-probe\"\nPLUGIN.version = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("hooks/pre_install.lua"),
        format!(
            "function PLUGIN:PreInstall(ctx)\n    return {{ version = ctx.version, url = \"{}/new.txt\", headers = {{ [\"x-token\"] = \"secret\" }}, attestation = {attestation} }}\nend\n",
            plugin_server.uri().replace("http://", "http://user:pass@")
        ),
    )
    .unwrap();
    let pinned = plugins.path().join("pinned");
    std::fs::write(&pinned, locked).unwrap();
    let mut vfox = Vfox::test();
    vfox.plugin_dir = plugins.path().to_path_buf();
    vfox.locked_checksum = Some(format!(
        "sha256:{}",
        xx::hash::file_hash_sha256(&pinned).unwrap()
    ));
    vfox.locked_url = Some(LockedUrl {
        url: locked_url,
        same_artifact: |locked, url| locked == url,
    });
    vfox.install_with_download_dir(
        "moved-probe",
        "nightly",
        installs.path().join("install"),
        installs.path().join("download"),
    )
    .await
}

async fn serve(server: &wiremock::MockServer, path: &str, body: &str) {
    wiremock::Mock::given(wiremock::matchers::path(path))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(body))
        .mount(server)
        .await;
}

#[tokio::test]
async fn the_locked_url_gets_the_plugin_credentials_only_on_the_plugins_server() {
    let plugin_server = wiremock::MockServer::start().await;
    let other = wiremock::MockServer::start().await;
    for server in [&plugin_server, &other] {
        serve(server, "/old.txt", "old").await;
        install_moved(server.uri() + "/old.txt", &plugin_server, "old", "nil")
            .await
            .unwrap();
    }
    let sent = |requests: Vec<wiremock::Request>| {
        requests
            .iter()
            .map(|r| {
                let header = |name| Some(r.headers.get(name)?.to_str().unwrap().to_string());
                (
                    r.url.path().to_string(),
                    header("x-token"),
                    header("authorization"),
                )
            })
            .collect::<Vec<_>>()
    };
    let old = |token: Option<&str>, login: Option<&str>| {
        vec![(
            "/old.txt".to_string(),
            token.map(str::to_string),
            login.map(str::to_string),
        )]
    };
    assert_eq!(
        sent(plugin_server.received_requests().await.unwrap()),
        // `user:pass`
        old(Some("secret"), Some("Basic dXNlcjpwYXNz"))
    );
    assert_eq!(
        sent(other.received_requests().await.unwrap()),
        old(None, None)
    );
}

#[tokio::test]
async fn a_locked_url_that_is_gone_falls_back_to_the_same_bytes_only() {
    let server = wiremock::MockServer::start().await;
    serve(&server, "/new.txt", "moved, same bytes").await;
    install_moved(
        server.uri() + "/old.txt",
        &server,
        "moved, same bytes",
        "nil",
    )
    .await
    .unwrap();
    install_moved(server.uri() + "/old.txt", &server, "other bytes", "nil")
        .await
        .unwrap_err();
}

#[tokio::test]
async fn a_locked_url_that_cannot_be_read_falls_back_to_the_plugins() {
    let server = wiremock::MockServer::start().await;
    serve(&server, "/new.txt", "moved, same bytes").await;
    install_moved("not a url".to_string(), &server, "moved, same bytes", "nil")
        .await
        .unwrap();
}

#[tokio::test]
async fn a_locked_build_the_plugins_attestation_does_not_cover_is_refused() {
    let server = wiremock::MockServer::start().await;
    serve(&server, "/old.txt", "old").await;
    let attestation = "{ cosign_sig_or_bundle_path = \"/nonexistent/new.sig\", cosign_public_key_path = \"/nonexistent/key.pub\" }";
    let err = install_moved(server.uri() + "/old.txt", &server, "old", attestation)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("mise lock --bump"), "{err}");
}
