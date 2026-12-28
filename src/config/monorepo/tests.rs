use super::*;
use crate::args::BackendArg;
use crate::backend::backend_type::BackendType;
use crate::plugins::PluginType;
use crate::tera::BASE_CONTEXT;
use crate::toolset::{ToolSource, install_state};
use dashmap::DashMap;
use std::fs;
use tempfile::TempDir;
use tokio::sync::OnceCell;

#[test]
fn test_dir_is_in_enclosing_monorepo() {
    // https://github.com/jdx/mise/discussions/11276: a worktree checked out inside
    // the main checkout, both setting monorepo_root = true.
    let selected = Path::new("/repo/.worktrees/wt");
    let enclosing = vec![PathBuf::from("/repo")];

    // the enclosing root itself, and anything between it and the selected root
    assert!(dir_is_in_enclosing_monorepo(
        Path::new("/repo"),
        selected,
        &enclosing
    ));
    assert!(dir_is_in_enclosing_monorepo(
        Path::new("/repo/.worktrees"),
        selected,
        &enclosing
    ));

    // the selected root and its subprojects
    assert!(!dir_is_in_enclosing_monorepo(
        selected, selected, &enclosing
    ));
    assert!(!dir_is_in_enclosing_monorepo(
        Path::new("/repo/.worktrees/wt/packages/api"),
        selected,
        &enclosing
    ));

    // above the enclosing root: still inherits normally
    assert!(!dir_is_in_enclosing_monorepo(
        Path::new("/"),
        selected,
        &enclosing
    ));
    assert!(!dir_is_in_enclosing_monorepo(
        Path::new("/home/user"),
        selected,
        &enclosing
    ));

    // no enclosing monorepo: nothing is ever skipped
    assert!(!dir_is_in_enclosing_monorepo(
        Path::new("/repo"),
        selected,
        &[]
    ));
}

#[test]
#[cfg(unix)]
fn test_dir_is_in_enclosing_monorepo_across_symlinked_prefix() {
    // `dir` comes from the cwd walk and the roots from a config's project_root, so
    // they can be different symlink spellings of the same path (Fedora Atomic's
    // /home -> /var/home). The raw prefix check misses; the resolved one must not.
    let tmp = TempDir::new().unwrap();
    let real = tmp.path().join("real");
    let selected = real.join("repo/.worktrees/wt");
    fs::create_dir_all(&selected).unwrap();
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let enclosing = vec![real.join("repo")];

    // the enclosing root, reached through the symlinked prefix
    let dir = link.join("repo");
    assert!(
        !dir.starts_with(&enclosing[0]),
        "raw check should miss here"
    );
    assert!(dir_is_in_enclosing_monorepo(&dir, &selected, &enclosing));

    // the selected root through that same prefix is still not skipped
    let dir = link.join("repo/.worktrees/wt");
    assert!(!dir_is_in_enclosing_monorepo(&dir, &selected, &enclosing));
}

#[test]
fn test_monorepo_lockfile_rollout() {
    let v = |s: &str| versions::Versioning::new(s).unwrap();

    assert!(!monorepo_lockfile_enabled_for_version(
        &v("2026.6.15"),
        None
    ));
    assert!(monorepo_lockfile_enabled_for_version(
        &v("2026.6.15"),
        Some(true)
    ));
    assert!(!monorepo_lockfile_enabled_for_version(
        &v("2027.6.0"),
        Some(false)
    ));
    assert!(monorepo_lockfile_enabled_for_version(&v("2027.6.0"), None));

    assert!(!should_warn_monorepo_lockfile_default(
        &v("2026.11.9"),
        None,
        true,
        true
    ));
    assert!(should_warn_monorepo_lockfile_default(
        &v("2026.12.0"),
        None,
        true,
        true
    ));
    assert!(should_warn_monorepo_lockfile_default(
        &v("2027.5.9"),
        None,
        true,
        true
    ));
    assert!(!should_warn_monorepo_lockfile_default(
        &v("2026.12.0"),
        None,
        false,
        true
    ));
    assert!(!should_warn_monorepo_lockfile_default(
        &v("2026.12.0"),
        None,
        true,
        false
    ));
    assert!(!should_warn_monorepo_lockfile_default(
        &v("2026.12.0"),
        Some(true),
        true,
        true
    ));
    assert!(!should_warn_monorepo_lockfile_default(
        &v("2026.12.0"),
        Some(false),
        true,
        true
    ));
    assert!(!should_warn_monorepo_lockfile_default(
        &v("2027.6.0"),
        None,
        true,
        true
    ));
}

#[tokio::test]
async fn test_monorepo_union_tool_request_set_preserves_matching_tools() -> Result<()> {
    let temp_dir = TempDir::new()?;
    let root = temp_dir.path();
    let api = root.join("apps/api");
    let web = root.join("apps/web");
    fs::create_dir_all(&api)?;
    fs::create_dir_all(&web)?;

    let root_config = root.join(".test.mise.toml");
    fs::write(
        &root_config,
        r#"
monorepo_root = true

[monorepo]
config_roots = ["apps/api", "apps/web"]
"#,
    )?;
    fs::write(
        api.join(".test.mise.toml"),
        r#"
[tools]
"github:jdx/mise-test-fixtures" = "1"
"#,
    )?;
    fs::write(
        web.join(".test.mise.toml"),
        r#"
[tools]
"github:jdx/mise-test-fixtures" = "2"
"#,
    )?;

    let mut config_files: ConfigMap = Default::default();
    config_files.insert(
        root_config.clone(),
        Arc::new(config_file::mise_toml::MiseToml::from_file(&root_config)?),
    );
    let config = Config {
        tera_ctx: BASE_CONTEXT.clone(),
        config_files,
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
    let config = Arc::new(config);

    assert_eq!(
        config.monorepo_config_root_dirs_with_filenames(&DEFAULT_CONFIG_FILENAMES)?,
        vec![api, web]
    );
    let trs = config.monorepo_union_tool_request_set().await?;
    let fixture_versions = trs
        .iter()
        .find(|(ba, _, _)| ba.short.contains("mise-test-fixtures"))
        .map(|(_, requests, _)| {
            requests
                .iter()
                .map(|request| request.version().to_string())
                .collect_vec()
        })
        .unwrap_or_default();

    assert_eq!(fixture_versions, vec!["1", "2"]);
    Ok(())
}

#[tokio::test]
async fn requests_carry_a_project_only_where_its_backend_differs() -> Result<()> {
    let config = Config::get().await?;
    let temp_dir = TempDir::new()?;
    let path = temp_dir.path().join(".test.mise.toml");
    fs::write(
        &path,
        r#"
[tools]
tiny = "1"
kit = { version = "1", flavor = "lime" }
pot = "1"
search = "1"
find = "1"

[tool_alias]
kit = "aqua:owner/kit[flavor=mint,size=2]"
pot = "aqua:owner/pot[flavor=mint]"
search = "ripgrep[flavor=mint]"
find = "ripgrep"
"#,
    )?;
    let mut config_files: ConfigMap = Default::default();
    config_files.insert(
        path.clone(),
        Arc::new(config_file::mise_toml::MiseToml::from_file(&path)?),
    );
    let project = project_tools(&config, temp_dir.path().to_path_buf(), &config_files)?;
    let requests = project
        .scope(|| config_files[&path].to_tool_request_set())?
        .in_project(&project);
    let request = |short: &str| {
        requests
            .tools
            .values()
            .flatten()
            .find(|request| request.ba().short == short)
            .unwrap()
    };

    assert!(request("tiny").ba().project().is_none());
    // The name of the registry tool that a bare alias stands for has no options, so they
    // are all that tells this one apart from an alias without them.
    let search = request("search").ba();
    assert_eq!(search.full(), request("find").ba().full());
    assert!(search.backend_alias_opts().is_some());
    let named = ToolRequest::new(
        Arc::new(BackendArg::from("search")),
        "2",
        ToolSource::Argument,
    )?;
    assert_eq!(
        named.in_project(&project).options().opts.get("flavor"),
        Some(&toml::Value::String("mint".into()))
    );
    for (short, full, flavor) in [
        ("kit", "aqua:owner/kit", "lime"),
        ("pot", "aqua:owner/pot", "mint"),
    ] {
        let request = request(short);
        assert!(request.ba().project().is_some());
        assert_eq!(request.ba().full_without_opts(), full);
        assert_eq!(
            request.options().opts.get("flavor"),
            Some(&toml::Value::String(flavor.into()))
        );
    }
    // Outside of its project the name is still nothing mise knows.
    assert_eq!(BackendArg::from("kit").full(), "kit");
    Ok(())
}

/// A request that gets another project's backend is still for the platforms that its own
/// `[tool_alias]` says.
#[tokio::test]
async fn a_request_keeps_its_os_limit_on_another_backend() -> Result<()> {
    let config = Config::get().await?;
    let temp_dir = TempDir::new()?;
    let path = temp_dir.path().join(".test.mise.toml");
    fs::write(
        &path,
        r#"
[tools]
kit = "1"
apollo-ios = "1"

[tool_alias.kit]
backend = "aqua:owner/kit"
os = "windows/x64"

[tool_alias]
apollo-ios = "github:apollographql/apollo-ios"
"#,
    )?;
    let mut config_files: ConfigMap = Default::default();
    config_files.insert(
        path.clone(),
        Arc::new(config_file::mise_toml::MiseToml::from_file(&path)?),
    );
    let project = project_tools(&config, temp_dir.path().to_path_buf(), &config_files)?;
    let requests = project
        .scope(|| config_files[&path].to_tool_request_set())?
        .in_project(&project);
    let request = |short: &str| {
        (requests.tools.values().flatten())
            .find(|request| request.ba().short == short)
            .unwrap()
            .clone()
    };

    let kit = request("kit");
    let other = ToolRequest::new(
        Arc::new(BackendArg::new(
            "kit".into(),
            Some("github:owner/kit".into()),
        )),
        "1",
        ToolSource::Argument,
    )?;
    let limit = Some(vec!["windows/x64".to_string()]);
    assert_eq!(kit.ba().os_limit(), limit);
    assert_eq!(other.ba().os_limit(), None);
    let moved = kit.clone().provided_by(&other);
    assert_eq!(moved.ba().full(), "github:owner/kit");
    assert_eq!(moved.ba().os_limit(), limit);
    // It has no project anymore, but still counts for other platforms than `other` does.
    assert!(moved.ba().project().is_none());
    assert!(!same_install(&moved, &other));
    assert!(same_install(&moved, &moved.clone()));
    assert_eq!(other.provided_by(&kit).ba().os_limit(), None);
    let recorded = kit.with_recorded_backend("github:owner/kit");
    assert_eq!(recorded.ba().os_limit(), limit);

    // The alias names the registry's backend, but not the registry's limit.
    let ios = request("apollo-ios");
    assert!(ios.ba().project().is_some());
    assert_eq!(ios.ba().os_limit(), None);
    assert!(BackendArg::from("apollo-ios").os_limit().is_some());
    Ok(())
}

/// A project's `[plugins]` entry decides the type of a plugin, as it does when mise runs
/// there, whatever plugin of that name is installed.
#[tokio::test]
async fn declared_plugin_type_wins_over_an_installed_plugin() -> Result<()> {
    let config = Config::get().await?;
    install_state::add_plugin("declared-kit", PluginType::Asdf).await?;
    install_state::add_plugin("declared-pot", PluginType::Vfox).await?;
    let temp_dir = TempDir::new()?;
    let path = temp_dir.path().join(".test.mise.toml");
    fs::write(
        &path,
        r#"
[tools]
declared-kit = "1"
declared-pot = "1"

[plugins]
"vfox:declared-kit" = "https://example.com/kit"
"#,
    )?;
    let mut config_files: ConfigMap = Default::default();
    config_files.insert(
        path.clone(),
        Arc::new(config_file::mise_toml::MiseToml::from_file(&path)?),
    );
    let project = project_tools(&config, temp_dir.path().to_path_buf(), &config_files)?;
    let requests = project
        .scope(|| config_files[&path].to_tool_request_set())?
        .in_project(&project);

    for (short, in_project) in [("declared-kit", true), ("declared-pot", false)] {
        let ba = requests.tools.keys().find(|ba| ba.short == short).unwrap();
        let request = &requests.tools[ba][0];
        assert_eq!(request.ba().full(), format!("vfox:{short}"));
        assert_eq!(request.ba().backend_type(), BackendType::Vfox);
        assert_eq!(request.ba().project().is_some(), in_project);
    }
    assert_eq!(
        BackendArg::from("declared-kit").backend_type(),
        BackendType::Asdf
    );
    Ok(())
}
