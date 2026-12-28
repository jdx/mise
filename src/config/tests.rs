use insta::assert_debug_snapshot;
use std::collections::BTreeMap;
use std::fs::{self, File};
use tempfile::TempDir;

use super::*;

#[test]
fn test_plugin_entry_to_url_keeps_ref_outside_shorthand_expansion() {
    assert_eq!(
        plugin_entry_to_url("owner/repo#v1.2.0"),
        "https://github.com/owner/repo.git#v1.2.0"
    );
    assert_eq!(
        plugin_entry_to_url("owner/repo"),
        "https://github.com/owner/repo.git"
    );
    assert_eq!(
        plugin_entry_to_url("https://example.com/repo.git#main"),
        "https://example.com/repo.git#main"
    );
    for entry in [
        "git::ssh://git@example.com:7999/org/repo.git//plugin?ref=v1.2.0",
        "git::https://example.com/org/repo.git//plugin?ref=v1.2.0",
        "git::https://example.com/org/repo.git//plugin",
    ] {
        assert_eq!(plugin_entry_to_url(entry), entry);
    }
}

#[tokio::test]
async fn test_load() {
    let config = Config::reset().await.unwrap();
    assert_debug_snapshot!(config);
}

#[tokio::test]
async fn test_reset_reloads_settings() {
    let _settings = crate::test::SettingsGuard::lock();
    Settings::reset(None);
    let before = Settings::get();

    Config::reset().await.unwrap();
    let after = Settings::get();

    assert!(!Arc::ptr_eq(&before, &after));
}

#[tokio::test]
async fn test_get_tool_opts_with_overrides_keeps_inline_opts_with_config_entry() -> Result<()> {
    crate::toolset::install_state::init().await?;

    let source = crate::toolset::ToolSource::MiseToml(PathBuf::from("mise.toml"));
    let resolved_ba = Arc::new(BackendArg::from("github:jdx/mise-test-fixtures"));
    let config_opts =
        crate::toolset::parse_tool_options("api_url=https://config.example/api/v3,foo=config");
    let mut trs = ToolRequestSet::new();
    trs.add_version(
        crate::toolset::ToolRequest::new_with_options(
            resolved_ba,
            "1.0.0",
            config_opts,
            source.clone(),
        )?,
        &source,
    );

    let mut repo_urls = HashMap::new();
    repo_urls.insert(
        "tiny".to_string(),
        "github:jdx/mise-test-fixtures".to_string(),
    );
    let config = Config {
        tera_ctx: BASE_CONTEXT.clone(),
        config_files: Default::default(),
        bootstrap_config_maps: vec![],
        bootstrap_dry_run_unresolved_vars: Default::default(),
        env: OnceCell::new(),
        env_with_sources: OnceCell::new(),
        shorthands: Default::default(),
        shorthands_settings: Settings::get(),
        hooks: OnceCell::new(),
        tasks_cache: Arc::new(DashMap::new()),
        workspace_project_graph_cache: Mutex::new(None),
        daemons: Default::default(),
        daemons_dir: None,
        unseen_dir: None,
        tool_request_set: OnceCell::new(),
        toolset: OnceCell::new(),
        dir_view: None,
        all_aliases: Default::default(),
        aliases: Default::default(),
        project_root: Default::default(),
        repo_urls,
        shell_aliases: Default::default(),
        tera_files: Default::default(),
        vars: Default::default(),
        vars_results: OnceCell::new(),
        lockfile_discovery: Default::default(),
        monorepo_lockfile_root: Default::default(),
    };
    config.tool_request_set.set(trs).ok();
    let config = Arc::new(config);
    let ba = Arc::new(BackendArg::new_raw(
        "tiny".to_string(),
        Some("github:jdx/mise-test-fixtures".to_string()),
        "jdx/mise-test-fixtures".to_string(),
        Some(crate::toolset::parse_tool_options(
            "api_url=https://inline.example/api/v3",
        )),
        crate::args::BackendResolution::new(true),
    ));

    let opts = config.get_tool_opts_with_overrides(&ba).await?;

    assert_eq!(opts.get("api_url"), Some("https://inline.example/api/v3"));
    assert_eq!(opts.get("foo"), Some("config"));
    Ok(())
}

#[tokio::test]
async fn test_get_tool_opts_with_overrides_keeps_inline_opts_without_config_entry() -> Result<()> {
    let config = Config::reset().await?;
    let ba = Arc::new(BackendArg::from(
        "tiny[api_url=https://inline.example/api/v3]",
    ));

    let opts = config.get_tool_opts_with_overrides(&ba).await?;

    assert_eq!(opts.get("api_url"), Some("https://inline.example/api/v3"));
    Ok(())
}

#[tokio::test]
async fn pipx_aliases_keep_their_tool_spelling() -> Result<()> {
    crate::backend::load_tools().await?;
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("mise.toml");
    fs::write(
        &path,
        r#"
[alias."pipx:black"]
versions = { stable = "24.10.0" }
[alias.formatter]
backend = "pipx:black"
"#,
    )?;
    let mut files: ConfigMap = Default::default();
    files.insert(
        path.clone(),
        Arc::new(config_file::mise_toml::MiseToml::from_file(&path)?),
    );
    let all_aliases = load_aliases(&files)?;
    assert_eq!(
        all_aliases["formatter"].backend.as_deref(),
        Some("pipx:black")
    );
    let config = Config {
        tera_ctx: BASE_CONTEXT.clone(),
        config_files: Default::default(),
        bootstrap_config_maps: vec![],
        bootstrap_dry_run_unresolved_vars: Default::default(),
        env: OnceCell::new(),
        env_with_sources: OnceCell::new(),
        shorthands: Default::default(),
        shorthands_settings: Settings::get(),
        hooks: OnceCell::new(),
        tasks_cache: Arc::new(DashMap::new()),
        workspace_project_graph_cache: Mutex::new(None),
        daemons: Default::default(),
        daemons_dir: None,
        unseen_dir: None,
        tool_request_set: OnceCell::new(),
        toolset: OnceCell::new(),
        dir_view: None,
        all_aliases,
        aliases: Default::default(),
        project_root: Default::default(),
        repo_urls: Default::default(),
        shell_aliases: Default::default(),
        tera_files: Default::default(),
        vars: Default::default(),
        vars_results: OnceCell::new(),
        lockfile_discovery: Default::default(),
        monorepo_lockfile_root: Default::default(),
    };
    let legacy = crate::backend::get(&BackendArg::from("pipx:black")).unwrap();
    let preferred = crate::backend::get(&BackendArg::from("pypi:black")).unwrap();
    assert_eq!(config.resolve_alias(&legacy, "stable").await?, "24.10.0");
    assert_eq!(config.resolve_alias(&preferred, "stable").await?, "stable");
    Ok(())
}

#[tokio::test]
async fn test_resolve_tool_opts_tracks_alias_config_and_inline_sources() -> Result<()> {
    crate::toolset::install_state::init().await?;

    let source = crate::toolset::ToolSource::MiseToml(PathBuf::from("mise.toml"));
    let config_ba = Arc::new(BackendArg::from("tiny"));
    let config_opts = crate::toolset::parse_tool_options("asset_pattern=config-pattern,bar=config");
    let mut trs = ToolRequestSet::new();
    trs.add_version(
        crate::toolset::ToolRequest::new_with_options(
            config_ba,
            "1.0.0",
            config_opts,
            source.clone(),
        )?,
        &source,
    );

    let mut all_aliases = AliasMap::default();
    all_aliases.insert(
        "tiny".to_string(),
        Alias {
            backend: Some(
                "github:jdx/mise-test-fixtures[api_url=https://alias.example/api/v3,asset_pattern=alias-pattern,foo=alias]"
                    .to_string(),
            ),
            versions: Default::default(),
            metadata: Default::default(),
        },
    );
    let config = Config {
        tera_ctx: BASE_CONTEXT.clone(),
        config_files: Default::default(),
        bootstrap_config_maps: vec![],
        bootstrap_dry_run_unresolved_vars: Default::default(),
        env: OnceCell::new(),
        env_with_sources: OnceCell::new(),
        shorthands: Default::default(),
        shorthands_settings: Settings::get(),
        hooks: OnceCell::new(),
        tasks_cache: Arc::new(DashMap::new()),
        workspace_project_graph_cache: Mutex::new(None),
        daemons: Default::default(),
        daemons_dir: None,
        unseen_dir: None,
        tool_request_set: OnceCell::new(),
        toolset: OnceCell::new(),
        dir_view: None,
        all_aliases,
        aliases: Default::default(),
        project_root: Default::default(),
        repo_urls: Default::default(),
        shell_aliases: Default::default(),
        tera_files: Default::default(),
        vars: Default::default(),
        vars_results: OnceCell::new(),
        lockfile_discovery: Default::default(),
        monorepo_lockfile_root: Default::default(),
    };
    config.tool_request_set.set(trs).ok();
    let config = Arc::new(config);
    let ba = Arc::new(BackendArg::from(
        "tiny[api_url=https://inline.example/api/v3]",
    ));

    let resolved = config.resolve_tool_opts_with_overrides(&ba).await?;
    let opts = resolved.effective();

    assert_eq!(opts.get("api_url"), Some("https://inline.example/api/v3"));
    assert_eq!(opts.get("asset_pattern"), Some("config-pattern"));
    assert_eq!(opts.get("foo"), Some("alias"));
    assert_eq!(opts.get("bar"), Some("config"));
    assert_eq!(
        resolved.source_for_key("api_url"),
        Some(crate::toolset::ToolOptionSource::InlineBackendArg)
    );
    assert_eq!(
        resolved.source_for_key("asset_pattern"),
        Some(crate::toolset::ToolOptionSource::Config)
    );
    assert_eq!(
        resolved.source_for_key("foo"),
        Some(crate::toolset::ToolOptionSource::BackendAlias)
    );
    Ok(())
}

#[tokio::test]
async fn test_resolve_tool_opts_prefers_config_over_install_manifest_opts() -> Result<()> {
    crate::toolset::install_state::init().await?;

    let source = crate::toolset::ToolSource::MiseToml(PathBuf::from("mise.toml"));
    let config_ba = Arc::new(BackendArg::from("http:manifest-opts"));
    let config_opts =
        crate::toolset::parse_tool_options("version_json_path=.current,config_only=true");
    let mut trs = ToolRequestSet::new();
    trs.add_version(
        crate::toolset::ToolRequest::new_with_options(
            config_ba,
            "1.0.0",
            config_opts,
            source.clone(),
        )?,
        &source,
    );

    let mut manifest_opts = BTreeMap::new();
    manifest_opts.insert(
        "version_json_path".to_string(),
        toml::Value::String(".manifest".to_string()),
    );
    manifest_opts.insert(
        "manifest_only".to_string(),
        toml::Value::String("true".to_string()),
    );
    let ba = Arc::new(BackendArg::from(
        crate::toolset::install_state::InstallStateTool {
            short: "http:manifest-opts".to_string(),
            full: Some("http:manifest-opts".to_string()),
            versions: vec!["1.0.0".to_string()],
            explicit_backend: true,
            opts: manifest_opts,
            installs_path: None,
        },
    ));

    let config = Config {
        tera_ctx: BASE_CONTEXT.clone(),
        config_files: Default::default(),
        bootstrap_config_maps: vec![],
        bootstrap_dry_run_unresolved_vars: Default::default(),
        env: OnceCell::new(),
        env_with_sources: OnceCell::new(),
        shorthands: Default::default(),
        shorthands_settings: Settings::get(),
        hooks: OnceCell::new(),
        tasks_cache: Arc::new(DashMap::new()),
        workspace_project_graph_cache: Mutex::new(None),
        daemons: Default::default(),
        daemons_dir: None,
        unseen_dir: None,
        tool_request_set: OnceCell::new(),
        toolset: OnceCell::new(),
        dir_view: None,
        all_aliases: Default::default(),
        aliases: Default::default(),
        project_root: Default::default(),
        repo_urls: Default::default(),
        shell_aliases: Default::default(),
        tera_files: Default::default(),
        vars: Default::default(),
        vars_results: OnceCell::new(),
        lockfile_discovery: Default::default(),
        monorepo_lockfile_root: Default::default(),
    };
    config.tool_request_set.set(trs).ok();
    let config = Arc::new(config);

    let resolved = config.resolve_tool_opts_with_overrides(&ba).await?;
    let opts = resolved.effective();

    assert_eq!(opts.get("version_json_path"), Some(".current"));
    assert_eq!(
        resolved.source_for_key("version_json_path"),
        Some(crate::toolset::ToolOptionSource::Config)
    );
    assert_eq!(opts.get("manifest_only"), Some("true"));
    assert_eq!(
        resolved.source_for_key("manifest_only"),
        Some(crate::toolset::ToolOptionSource::InstallManifest)
    );
    assert_eq!(opts.get("config_only"), Some("true"));
    assert_eq!(
        resolved.source_for_key("config_only"),
        Some(crate::toolset::ToolOptionSource::Config)
    );
    Ok(())
}

#[tokio::test]
async fn test_resolve_tool_opts_prefers_s3_listing_config_over_install_manifest_opts() -> Result<()>
{
    crate::toolset::install_state::init().await?;

    let source = crate::toolset::ToolSource::MiseToml(PathBuf::from("mise.toml"));
    let config_ba = Arc::new(BackendArg::from("s3:manifest-opts"));
    let config_opts =
        crate::toolset::parse_tool_options("version_prefix=current/,version_regex=current-(.*)");
    let mut trs = ToolRequestSet::new();
    trs.add_version(
        crate::toolset::ToolRequest::new_with_options(
            config_ba,
            "1.0.0",
            config_opts,
            source.clone(),
        )?,
        &source,
    );

    let mut manifest_opts = BTreeMap::new();
    manifest_opts.insert(
        "version_prefix".to_string(),
        toml::Value::String("manifest/".to_string()),
    );
    manifest_opts.insert(
        "version_regex".to_string(),
        toml::Value::String("manifest-(.*)".to_string()),
    );
    manifest_opts.insert(
        "endpoint".to_string(),
        toml::Value::String("https://manifest.example".to_string()),
    );
    let ba = Arc::new(BackendArg::from(
        crate::toolset::install_state::InstallStateTool {
            short: "s3:manifest-opts".to_string(),
            full: Some("s3:manifest-opts".to_string()),
            versions: vec!["1.0.0".to_string()],
            explicit_backend: true,
            opts: manifest_opts,
            installs_path: None,
        },
    ));

    let config = Config {
        tera_ctx: BASE_CONTEXT.clone(),
        config_files: Default::default(),
        bootstrap_config_maps: vec![],
        bootstrap_dry_run_unresolved_vars: Default::default(),
        env: OnceCell::new(),
        env_with_sources: OnceCell::new(),
        shorthands: Default::default(),
        shorthands_settings: Settings::get(),
        hooks: OnceCell::new(),
        tasks_cache: Arc::new(DashMap::new()),
        workspace_project_graph_cache: Mutex::new(None),
        daemons: Default::default(),
        daemons_dir: None,
        unseen_dir: None,
        tool_request_set: OnceCell::new(),
        toolset: OnceCell::new(),
        dir_view: None,
        all_aliases: Default::default(),
        aliases: Default::default(),
        project_root: Default::default(),
        repo_urls: Default::default(),
        shell_aliases: Default::default(),
        tera_files: Default::default(),
        vars: Default::default(),
        vars_results: OnceCell::new(),
        lockfile_discovery: Default::default(),
        monorepo_lockfile_root: Default::default(),
    };
    config.tool_request_set.set(trs).ok();
    let config = Arc::new(config);

    let resolved = config.resolve_tool_opts_with_overrides(&ba).await?;
    let opts = resolved.effective();

    assert_eq!(opts.get("version_prefix"), Some("current/"));
    assert_eq!(
        resolved.source_for_key("version_prefix"),
        Some(crate::toolset::ToolOptionSource::Config)
    );
    assert_eq!(opts.get("version_regex"), Some("current-(.*)"));
    assert_eq!(
        resolved.source_for_key("version_regex"),
        Some(crate::toolset::ToolOptionSource::Config)
    );
    assert_eq!(opts.get("endpoint"), Some("https://manifest.example"));
    assert_eq!(
        resolved.source_for_key("endpoint"),
        Some(crate::toolset::ToolOptionSource::InstallManifest)
    );
    Ok(())
}

#[tokio::test]
async fn test_resolve_tool_opts_prefers_env_backend_override_over_alias_opts() -> Result<()> {
    crate::env::set_var("MISE_BACKENDS_ENV_OPTS_TEST", "github:env/repo[foo=env]");

    let result = async {
        let mut all_aliases = AliasMap::default();
        all_aliases.insert(
            "env-opts-test".to_string(),
            Alias {
                backend: Some("github:alias/repo[foo=alias,bar=alias]".to_string()),
                versions: Default::default(),
                metadata: Default::default(),
            },
        );
        let config = Config {
            tera_ctx: BASE_CONTEXT.clone(),
            config_files: Default::default(),
            bootstrap_config_maps: vec![],
            bootstrap_dry_run_unresolved_vars: Default::default(),
            env: OnceCell::new(),
            env_with_sources: OnceCell::new(),
            shorthands: Default::default(),
            shorthands_settings: Settings::get(),
            hooks: OnceCell::new(),
            tasks_cache: Arc::new(DashMap::new()),
            workspace_project_graph_cache: Mutex::new(None),
            daemons: Default::default(),
            daemons_dir: None,
            unseen_dir: None,
            tool_request_set: OnceCell::new(),
            toolset: OnceCell::new(),
            dir_view: None,
            all_aliases,
            aliases: Default::default(),
            project_root: Default::default(),
            repo_urls: Default::default(),
            shell_aliases: Default::default(),
            tera_files: Default::default(),
            vars: Default::default(),
            vars_results: OnceCell::new(),
            lockfile_discovery: Default::default(),
            monorepo_lockfile_root: Default::default(),
        };
        config.tool_request_set.set(ToolRequestSet::new()).ok();
        let config = Arc::new(config);
        let ba = Arc::new(BackendArg::from("env-opts-test"));

        let resolved = config.resolve_tool_opts_with_overrides(&ba).await?;
        let opts = resolved.effective();

        assert_eq!(ba.full(), "github:env/repo[foo=env]");
        assert_eq!(opts.get("foo"), Some("env"));
        assert_eq!(opts.get("bar"), None);
        assert_eq!(
            resolved.source_for_key("foo"),
            Some(crate::toolset::ToolOptionSource::BackendAlias)
        );
        Ok(())
    }
    .await;

    crate::env::remove_var("MISE_BACKENDS_ENV_OPTS_TEST");

    result
}

#[tokio::test]
async fn test_load_all_config_files_skips_directories() -> Result<()> {
    let _config = Config::get().await?;
    let temp_dir = TempDir::new()?;
    let temp_path = temp_dir.path();

    let sub_dir = temp_path.join("subdir");
    fs::create_dir(&sub_dir)?;

    let file1_path = temp_path.join("config1.toml");
    let file2_path = temp_path.join("config2.toml");
    File::create(&file1_path)?;
    File::create(&file2_path)?;

    fs::write(&file1_path, "key1 = 'value1'")?;
    fs::write(&file2_path, "key2 = 'value2'")?;

    let config_filenames = vec![file1_path.clone(), file2_path.clone(), sub_dir.clone()];
    let idiomatic_filenames = BTreeMap::new();

    let result = load_all_config_files(&config_filenames, &idiomatic_filenames).await?;

    // the result should have only two entries for the files, the directory should not be present
    assert_eq!(result.len(), 2);

    // Check that the directory is not in the result
    assert!(result.contains_key(&file1_path));
    assert!(result.contains_key(&file2_path));
    assert!(!result.contains_key(&sub_dir));

    Ok(())
}

#[test]
fn test_matching_idiomatic_tools_uses_relative_paths() {
    let idiomatic_filenames = BTreeMap::from([
        (
            "subdir/tool.json".to_string(),
            vec!["nested-tool".to_string()],
        ),
        ("tool.json".to_string(), vec!["root-tool".to_string()]),
    ]);

    assert_eq!(
        matching_idiomatic_tools(
            Path::new("/tmp/project/subdir/tool.json"),
            &idiomatic_filenames
        ),
        vec!["nested-tool"]
    );
}

#[tokio::test]
async fn test_get_repo_url_ssh() -> Result<()> {
    let config = Config::reset().await?;
    let urls = [
        "ssh://git@gitlab.dev/mobile/asdf-gitique.git",
        "git@github.com:user/repo.git",
        "git://example.com/repo.git",
        "http://example.com/repo.git",
        "https://example.com/repo.git",
    ];

    for url in urls {
        assert!(
            config.get_repo_url(url).is_some(),
            "URL should be considered valid: {url}"
        );
    }
    Ok(())
}

#[test]
fn test_get_repo_url_preserves_explicit_local_paths() {
    let temp = tempfile::tempdir().unwrap();
    let local_asdf = temp
        .path()
        .join("plugins/local-asdf")
        .to_string_lossy()
        .into_owned();
    let local_vfox = temp
        .path()
        .join("plugins/local-vfox")
        .to_string_lossy()
        .into_owned();
    let repo_urls = HashMap::from([
        ("local-asdf".to_string(), local_asdf.clone()),
        ("vfox:local-vfox".to_string(), local_vfox.clone()),
        ("remote-asdf".to_string(), "owner/asdf-plugin".to_string()),
        (
            "vfox:remote-vfox".to_string(),
            "owner/vfox-plugin".to_string(),
        ),
        (
            "asdf:explicit-asdf".to_string(),
            "owner/asdf-plugin".to_string(),
        ),
        (
            "vfox-backend:explicit-backend".to_string(),
            "owner/backend-plugin".to_string(),
        ),
    ]);
    let config = Config {
        tera_ctx: BASE_CONTEXT.clone(),
        config_files: Default::default(),
        bootstrap_config_maps: vec![],
        bootstrap_dry_run_unresolved_vars: Default::default(),
        env: OnceCell::new(),
        env_with_sources: OnceCell::new(),
        shorthands: Default::default(),
        shorthands_settings: Settings::get(),
        hooks: OnceCell::new(),
        tasks_cache: Arc::new(DashMap::new()),
        workspace_project_graph_cache: Mutex::new(None),
        daemons: Default::default(),
        daemons_dir: None,
        unseen_dir: None,
        tool_request_set: OnceCell::new(),
        toolset: OnceCell::new(),
        dir_view: None,
        all_aliases: Default::default(),
        aliases: Default::default(),
        project_root: Default::default(),
        repo_urls,
        shell_aliases: Default::default(),
        tera_files: Default::default(),
        vars: Default::default(),
        vars_results: OnceCell::new(),
        lockfile_discovery: Default::default(),
        monorepo_lockfile_root: Default::default(),
    };

    assert_eq!(
        config.get_repo_url("local-asdf").as_deref(),
        Some(local_asdf.as_str())
    );
    assert_eq!(
        config.get_repo_url("local-vfox").as_deref(),
        Some(local_vfox.as_str())
    );
    assert_eq!(
        config.get_repo_url("remote-asdf").as_deref(),
        Some("https://github.com/owner/asdf-plugin.git")
    );
    assert_eq!(
        config.get_repo_url("remote-vfox").as_deref(),
        Some("https://github.com/owner/vfox-plugin.git")
    );
    assert_eq!(
        config.get_configured_plugin_type("local-vfox"),
        Some(PluginType::Vfox)
    );
    assert_eq!(
        config.get_configured_plugin_type("explicit-asdf"),
        Some(PluginType::Asdf)
    );
    assert_eq!(
        config.get_configured_plugin_type("explicit-backend"),
        Some(PluginType::VfoxBackend)
    );
    assert_eq!(config.get_configured_plugin_type("local-asdf"), None);
}
