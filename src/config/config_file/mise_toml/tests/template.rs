//! Rendering the templates in tool versions and options.

use super::*;

#[tokio::test]
async fn test_env_var_in_tool() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        r#"
        [env]
        TERRAFORM_VERSION = '1.0.0'
        JQ_PREFIX = '1.6'

        [tools]
        terraform = "{{env.TERRAFORM_VERSION}}"
        jq = { prefix = "{{ env.JQ_PREFIX }}" }
        "#,
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    assert_snapshot!(replace_path(&format!(
        "{:#?}",
        cf.to_tool_request_set().unwrap().tools
    )));
}

/// A `:` inside a template belongs to the template, not to a version selector, and the
/// template has not been rendered yet when the config is deserialized. Selectors must still
/// come out the other side, so this pins the rendered `ToolRequest`, not the raw string.
///
/// See: <https://github.com/jdx/mise/discussions/5531>
#[tokio::test]
async fn test_colon_in_templated_tool_version() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        r#"
        [env]
        BRANCH = 'main'

        [tools]
        terraform = "{{ exec(command='echo VER: 1.0.0') | split(pat=': ') | last | trim }}"
        jq = { ref = "{{ env.BRANCH }}" }
        node = "{% if true %}20.0.0{% else %}18.0.0{% endif %}"
        "#,
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let trs = cf.to_tool_request_set().unwrap();
    let version_of = |short: &str| {
        trs.tools
            .iter()
            .find(|(ba, _)| ba.short == short)
            .unwrap_or_else(|| panic!("{short} missing"))
            .1[0]
            .version()
    };
    // the colon belonged to the template, not to a selector
    assert_eq!(version_of("terraform"), "1.0.0");
    // ...and a real selector still survives being rendered late
    assert_eq!(version_of("jq"), "ref:main");
    assert_eq!(version_of("node"), "20.0.0");
}

/// The version is no longer validated at deserialize time, so a template that renders to an
/// unknown selector fails later and further from the config. Pin that the error still names
/// the file, the template, and what it became.
#[tokio::test]
async fn test_templated_tool_version_rendering_to_bad_selector() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        "[tools]\nterraform = \"{{ exec(command='echo bogus:1.0') | trim }}\"\n",
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let err = cf.to_tool_request_set().unwrap_err().to_string();
    assert!(err.contains("invalid version for terraform"), "{err}");
    assert!(err.contains(".test.mise.toml"), "{err}");
    assert!(err.contains("rendered to \"bogus:1.0\""), "{err}");
}

/// A filter that changes the deferred `version` fails without quoting the text, which can
/// hold a secret the filter changed past its redaction, and names the file, the tool and
/// the option instead.
#[tokio::test]
async fn test_changed_deferred_version_error_does_not_quote_the_text() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        r#"[tools]
"http:hello" = { version = "1.0.0", url = "{% set token = 'hunter2-secret' %}{% filter upper %}https://example.com/{{ token }}/{{ version }}{% endfilter %}" }
"#,
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let err = format!("{:?}", cf.to_tool_request_set().unwrap_err());
    file::remove_file(&p).unwrap();
    assert!(err.contains("a filter or section changed code"), "{err}");
    assert!(err.contains("in tool option url"), "{err}");
    assert!(err.contains("in the options of tool http:hello"), "{err}");
    assert!(err.contains(".test.mise.toml"), "{err}");
    assert!(!err.to_lowercase().contains("hunter2"), "{err}");
}

/// `os()` in a block that changes text is not deferred, so the block gets its value.
#[tokio::test]
async fn test_url_filter_block_changes_the_platform() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        r#"[tools]
"http:hello" = { version = "1.0.0", url = "https://example.com/{% filter upper %}{{ os(linux='a', macos='a', windows='a') }}{% endfilter %}" }
"#,
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let trs = cf.to_tool_request_set().unwrap();
    file::remove_file(&p).unwrap();
    let request = &trs.tools.values().next().unwrap()[0];
    assert_eq!(request.options().get("url"), Some("https://example.com/A"));
}

#[tokio::test]
async fn test_core_options_do_not_normalize_version_placeholder() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        r#"
        [tools]
        node = { version = "1.0.0", depends = ["{{version}}"], install_env = { FOO = "{{version}}" }, url = "https://example.com/{{version}}" }
        "#,
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let trs = cf.to_tool_request_set().unwrap();
    let node_req = trs
        .tools
        .iter()
        .find(|(ba, _)| ba.short == "node")
        .and_then(|(_, reqs)| reqs.first())
        .unwrap();
    let opts = node_req.options();

    assert_eq!(opts.depends, Some(vec!["{{version}}".to_string()]));
    assert_eq!(
        opts.install_env.get("FOO"),
        Some(&EnvValue::String("{{version}}".to_string()))
    );
    assert_eq!(opts.get("url"), Some("https://example.com/{version}"));
    file::remove_file(&p).unwrap();
}

/// A value substituted into a tool option at config load is data. The backend renders
/// the option again once the version and platform are known, and that render must give
/// the value back instead of evaluating template code inside it.
#[tokio::test]
async fn test_tool_option_substituted_value_is_not_rendered_again() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        r#"
        # the tool-option render reads [env] values as written
        [env]
        BRANCH = "{% raw %}{{exec(command='touch RAN')}}{% endraw %}"

        [tools]
        "http:preview" = { version = "1.0.0", url = "https://e/{{ env.BRANCH }}/{{ version }}/{{ os(linux='L', macos='L', windows='L') }}", postinstall = "{% raw %}{{ tools.x }}{% endraw %} {{ env.BRANCH }}" }
        "#,
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let trs = cf.to_tool_request_set().unwrap();
    let opts = trs
        .tools
        .iter()
        .find(|(ba, _)| ba.short == "http:preview")
        .and_then(|(_, reqs)| reqs.first())
        .unwrap()
        .options();
    let mut ctx = crate::tera::BASE_CONTEXT.clone();
    ctx.insert("version", "1.0.0");
    ctx.insert("tools", &BTreeMap::from([("x", "/bin/x")]));
    let mut engine = tera::Tera::default();
    engine.register_function("os", |_: tera::Kwargs, _: &tera::State| {
        Ok(tera::Value::from("L"))
    });
    let mut tera = crate::tera::TeraEngine::V2(Box::new(engine));
    let mut render = |s: &str| crate::tera::render_str(&mut tera, s, &ctx).unwrap();
    assert_eq!(
        render(opts.get("url").unwrap()),
        "https://e/{% raw %}{{exec(command='touch RAN')}}{% endraw %}/1.0.0/L"
    );
    assert_eq!(
        render(opts.postinstall().unwrap().0),
        "/bin/x {% raw %}{{exec(command='touch RAN')}}{% endraw %}"
    );
    file::remove_file(&p).unwrap();
}

/// `install_env` is the documented way to give a tool an environment for its
/// download, install, and verification steps, but as a core option it skipped
/// the tool-option template pass and its values reached the installer raw.
/// See: <https://github.com/jdx/mise/discussions/13306>
#[tokio::test]
async fn test_install_env_renders_templates() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        r#"
        [env]
        COMPAT_LIB_DIR = "/opt/curses-narrow-compat"

        [tools]
        node = { version = "1.0.0", install_env = { LD_LIBRARY_PATH = "{{env.COMPAT_LIB_DIR}}", KEEP = "{{version}}" } }
        "#,
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let trs = cf.to_tool_request_set().unwrap();
    let opts = trs
        .tools
        .iter()
        .find(|(ba, _)| ba.short == "node")
        .and_then(|(_, reqs)| reqs.first())
        .unwrap()
        .options();

    assert_eq!(
        opts.install_env.get("LD_LIBRARY_PATH"),
        Some(&EnvValue::String("/opt/curses-narrow-compat".to_string()))
    );
    // Nothing renders install_env again, so the version placeholder is left
    // as written rather than normalized the way backend options are.
    assert_eq!(
        opts.install_env.get("KEEP"),
        Some(&EnvValue::String("{{version}}".to_string()))
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_tool_options_preserve_quoted_literal_dotted_keys() {
    crate::toolset::install_state::init().await.unwrap();
    let cf = MiseToml::from_str(
        r#"
            [tools."aqua:example/vars-tool"]
            version = "1.0.0"
            fixture_version = "2.0.0"
            "vars.fixture_version" = "1.0.0"
            "#,
        std::path::Path::new("mise.toml"),
    )
    .unwrap();
    let trs = cf.to_tool_request_set().unwrap();
    let (_, requests, _) = trs.iter().next().unwrap();
    let opts = requests[0].options();

    assert_eq!(opts.get("fixture_version"), Some("2.0.0"));
    assert_eq!(opts.get("vars.fixture_version"), Some("1.0.0"));
}

#[tokio::test]
async fn test_http_url_defers_version_filters() {
    crate::toolset::install_state::init().await.unwrap();
    let cf = MiseToml::from_str(
        r#"
            [tools."http:foo"]
            version = "1.2.3--4--foobar"
            url = "https://example.com/{{ version }}/{{ version | replace(from='--4--foobar', to='') }}.tgz"
            "#,
        std::path::Path::new("mise.toml"),
    )
    .unwrap();
    let trs = cf.to_tool_request_set().unwrap();
    let (_, requests, _) = trs.iter().next().unwrap();

    assert_eq!(
        requests[0].options().get("url"),
        Some(
            "https://example.com/{{ version }}/{{ version | replace(from='--4--foobar', to='') }}.tgz"
        )
    );
}

#[tokio::test]
async fn test_env_source_var_in_tool() {
    let cwd = CWD.as_ref().unwrap();
    let script = cwd.join("set-go-version.sh");
    let config_file = cwd.join(".test.mise.toml");

    file::write(&script, "export MY_GO_VERSION=\"1.2.3\"\n").unwrap();
    file::write(
        &config_file,
        r#"
        [env]
        _.source = "./set-go-version.sh"

        [tools]
        go = "{{env.MY_GO_VERSION}}"
        "#,
    )
    .unwrap();

    let config = Config::reset().await.unwrap();
    let trs = config.get_tool_request_set().await.unwrap();
    let go_req = trs
        .tools
        .iter()
        .find(|(ba, _)| ba.short == "go")
        .and_then(|(_, reqs)| reqs.first())
        .unwrap();

    assert_eq!(go_req.version(), "1.2.3");

    file::remove_file(&config_file).unwrap();
    file::remove_file(&script).unwrap();
}

#[tokio::test]
async fn test_table_syntax_preserves_registry_defaults() {
    // Test for #8039: table syntax like `ansible = { version = "latest" }`
    // should preserve registry defaults (e.g. expose=["ansible-core"]).
    let _config = Config::get().await.unwrap();
    let cf = parse(formatdoc! {r#"
            [tools]
            ansible = {{ version = "latest" }}
        "#});
    let trs = cf.to_tool_request_set().unwrap();
    let tools = trs.tools;
    // Find the ansible tool request
    let ansible_requests = tools
        .iter()
        .find(|(ba, _)| ba.short == "ansible")
        .map(|(_, reqs)| reqs)
        .expect("ansible should be in tool request set");
    let opts = ansible_requests[0].options();
    assert_eq!(
        opts.opts.get("expose").and_then(toml::Value::as_array),
        Some(&vec![toml::Value::String("ansible-core".to_string())]),
        "registry default expose should be preserved with table syntax"
    );

    // Also verify that user-provided options override registry defaults
    let cf2 = parse(formatdoc! {r#"
            [tools]
            ansible = {{ version = "latest", expose = ["custom-core"] }}
        "#});
    let trs2 = cf2.to_tool_request_set().unwrap();
    let ansible2 = trs2
        .tools
        .iter()
        .find(|(ba, _)| ba.short == "ansible")
        .map(|(_, reqs)| reqs)
        .expect("ansible should be in tool request set");
    let opts2 = ansible2[0].options();
    assert_eq!(
        opts2.opts.get("expose").and_then(toml::Value::as_array),
        Some(&vec![toml::Value::String("custom-core".to_string())]),
        "user-provided expose should override the registry default"
    );

    let cf3 = parse(formatdoc! {r#"
            [tools]
            ansible = {{ version = "latest", uvx = false, expose = [] }}
        "#});
    let trs3 = cf3.to_tool_request_set().unwrap();
    let ansible3 = trs3
        .tools
        .iter()
        .find(|(ba, _)| ba.short == "ansible")
        .map(|(_, reqs)| reqs)
        .expect("ansible should be in tool request set");
    let opts3 = ansible3[0].options();
    assert_eq!(
        opts3.opts.get("expose").and_then(toml::Value::as_array),
        Some(&vec![]),
        "an empty user-provided expose should clear the registry default"
    );
}

#[tokio::test]
async fn test_table_syntax_registry_defaults_follow_the_version_range() {
    // hk installs from packslip (with a `workflow` option) from 1.58.1 on
    // and from aqua before that. A table-syntax request must take the
    // defaults of the entry its version selects, not of the first entry.
    let _config = Config::get().await.unwrap();
    let workflow = |version: &str| {
        let cf = parse(formatdoc! {r#"
                [tools]
                hk = {{ version = "{version}" }}
            "#});
        let trs = cf.to_tool_request_set().unwrap();
        let (_, requests) = trs
            .tools
            .iter()
            .find(|(ba, _)| ba.short == "hk")
            .expect("hk should be in tool request set");
        requests[0].options().opts.get("workflow").cloned()
    };
    assert_eq!(
        workflow("1.58.1"),
        Some(toml::Value::Array(vec![
            "release.yml".into(),
            "release.yml@refs/heads/main".into(),
        ]))
    );
    assert_eq!(workflow("1.57.0"), None);
}

#[tokio::test]
async fn test_table_syntax_user_opts_override_registry_defaults() {
    let _config = Config::get().await.unwrap();
    let cf = parse(formatdoc! {r#"
            [tools]
            podman = {{ version = "latest", rename_exe = "podman-remote" }}
        "#});
    let trs = cf.to_tool_request_set().unwrap();
    let podman = trs
        .tools
        .iter()
        .find(|(ba, _)| ba.short == "podman")
        .map(|(_, reqs)| reqs)
        .expect("podman should be in tool request set");

    assert_eq!(
        podman[0].options().get("rename_exe"),
        Some("podman-remote"),
        "user-provided rename_exe should override the registry default"
    );
}

#[tokio::test]
async fn test_npm_table_syntax_preserves_aube_install_options() {
    let _config = Config::get().await.unwrap();
    let cf = parse(formatdoc! {r#"
            [tools]
            "npm:gws-axi" = {{
                version = "0.17.0",
                allow_low_downloads = true,
                trust_policy_excludes = ["undici"]
            }}
        "#});
    let trs = cf.to_tool_request_set().unwrap();
    let request = trs
        .tools
        .iter()
        .find(|(ba, _)| ba.short == "npm:gws-axi")
        .map(|(_, requests)| &requests[0])
        .expect("npm request should be in tool request set");
    let options = request.options();

    // Backend scalar options are normalized to strings by ToolOptions.
    assert_eq!(
        options.opts.get("allow_low_downloads"),
        Some(&toml::Value::String("true".to_string()))
    );
    assert_eq!(
        options.opts.get("trust_policy_excludes"),
        Some(&toml::Value::Array(vec![toml::Value::String(
            "undici".to_string()
        )]))
    );
}

/// A request keeps what its config renders per platform, so `mise lock` reads the options of the
/// platform it locks, with conditions, filters and values of the config as an install there does.
#[tokio::test]
async fn test_options_render_for_the_locked_platform() {
    use crate::backend::platform_target::PlatformTarget;
    use crate::platform::Platform;

    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        r#"
        [env]
        EXT = "zip"

        [tools."github:example/tool"]
        version = "1.0.0"
        matching = "{{ env.EXT }}"
        asset_pattern = "tool-{{ version }}-{{ os(macos='darwin') }}-{{ arch() | upper }}{% if os() == 'windows' %}.exe{% endif %}.{{ env.EXT }}"
        platforms.windows-arm64.bin_path = "{{ os() }}/bin"
        "#,
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let trs = cf.to_tool_request_set().unwrap();
    file::remove_file(&p).unwrap();
    let request = trs.tools.values().next().unwrap()[0].clone();
    let host = request.options();
    let pattern = |request: &crate::toolset::ToolRequest, platform: &str| {
        let target = PlatformTarget::new(Platform::parse(platform).unwrap());
        let options = request.for_target(&target).unwrap().options();
        assert_eq!(options.opts["matching"].as_str(), Some("zip"));
        options.opts["asset_pattern"].as_str().unwrap().to_string()
    };
    for (platform, expected) in [
        ("linux-x64", "tool-{{ version }}-linux-X64.zip"),
        ("macos-arm64", "tool-{{ version }}-darwin-ARM64.zip"),
        ("windows-arm64", "tool-{{ version }}-windows-ARM64.exe.zip"),
    ] {
        assert_eq!(pattern(&request, platform), expected, "{platform}");
        // Also once the options were resolved another way.
        let request = request.without_registry_options();
        assert_eq!(pattern(&request, platform), expected, "{platform}");
    }
    let windows = PlatformTarget::new(Platform::parse("windows-arm64").unwrap());
    let options = request.for_target(&windows).unwrap().options();
    assert_eq!(
        options.get_nested_string("platforms.windows-arm64.bin_path"),
        Some("windows/bin".to_string())
    );
    // The request itself still has this machine's options.
    assert_eq!(request.options(), host);

    // A value that did not come from the config is not replaced.
    let mut overridden = request.clone();
    overridden
        .options_mut()
        .opts
        .insert("asset_pattern".into(), "mine-*".into());
    assert_eq!(pattern(&overridden, "macos-arm64"), "mine-*");

    // A request that takes the options from this one renders them as it does.
    let expected = "tool-{{ version }}-darwin-ARM64.zip";
    let bare = crate::toolset::ToolRequest::new(
        Arc::new("github:example/tool".into()),
        "1.0.0",
        crate::toolset::ToolSource::Argument,
    )
    .unwrap();
    let mut named = bare.clone();
    named.apply_config_options(&request);
    assert_eq!(pattern(&named, "macos-arm64"), expected);
    assert_eq!(
        pattern(&bare.clone().provided_by(&request), "macos-arm64"),
        expected
    );
    // What it sets itself stays, also when the config renders the same here.
    let mut own = bare.clone();
    let here = host.opts["asset_pattern"].clone();
    own.set_options(crate::toolset::ToolVersionOptions {
        opts: [("asset_pattern".to_string(), here.clone())]
            .into_iter()
            .collect::<indexmap::IndexMap<_, _>>()
            .into(),
        ..Default::default()
    });
    own.apply_config_options(&request);
    assert_eq!(pattern(&own, "macos-arm64"), here.as_str().unwrap());
    assert_eq!(pattern(&own, "windows-arm64"), here.as_str().unwrap());

    // One provided by a request with plain options does not bring its own templates.
    let mut plain = bare.clone();
    plain.set_options(host.clone());
    assert_eq!(
        request.clone().provided_by(&plain).options().opts,
        request
            .clone()
            .provided_by(&plain)
            .for_target(&windows)
            .unwrap()
            .options()
            .opts
    );
}
