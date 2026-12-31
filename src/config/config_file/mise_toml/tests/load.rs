//! Reading a `mise.toml`: parsing, `[env]` and `[vars]`, tasks, trust and remote includes.

use super::*;
use test_log::test;

#[test]
fn history_preflight_rejects_an_unreadable_macos_settings_section() {
    let path = std::path::Path::new("/tmp/mise.toml");
    let bad = "[bootstrap.settings.macos]\n\
                   defaults_entries = [{ domain = \"com.apple.dock\", key = \"autohide\" }]\n";
    let err = super::MiseToml::for_history_preflight(bad, path).unwrap_err();
    assert!(format!("{err:#}").contains("invalid [bootstrap.settings.macos]"));
    let good = "[bootstrap.settings.macos.dock]\nautohide = true\n";
    let parsed = super::MiseToml::for_history_preflight(good, path).unwrap();
    let bootstrap = parsed.bootstrap.unwrap();
    assert_eq!(bootstrap.macos.dock["autohide"], toml::Value::Boolean(true));
}

#[test]
fn tasks_that_list_secrets_are_not_safe_config() {
    assert!(is_safe_config_body("[tasks.x]\nrun = 'echo'\n"));
    assert!(!is_safe_config_body(
        "[tasks.x]\nrun = 'echo'\nsecrets = ['A']\n"
    ));
    assert!(!is_safe_config_body(
        "tasks.x = { run = 'echo', secrets = [] }\n"
    ));
    assert!(is_safe_config_body("tasks.x = 'echo'\n"));
}

#[test]
fn test_resolve_plugin_source_path() {
    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("project/mise.toml");
    let absolute_plugin = temp.path().join("absolute/plugin");
    let home_plugin = dirs::HOME.join("plugins/example");

    for (source, expected) in [
        (
            absolute_plugin.to_string_lossy().into_owned(),
            absolute_plugin,
        ),
        (
            "./plugins/example".to_string(),
            temp.path().join("project/plugins/example"),
        ),
        ("../example".to_string(), temp.path().join("example")),
        ("~/plugins/example".to_string(), home_plugin),
    ] {
        assert_eq!(
            resolve_plugin_source_path(&config_path, source).unwrap(),
            expected.to_string_lossy()
        );
    }

    for source in [
        "https://github.com/example/plugin.git",
        "file:///tmp/plugin",
        "example/plugin",
    ] {
        assert_eq!(
            resolve_plugin_source_path(&config_path, source.to_string()).unwrap(),
            source
        );
    }
}

#[test]
fn test_parse_monorepo_project_overrides() {
    let config = toml::from_str::<MiseToml>(indoc! {r#"
            [monorepo.projects."node:app"]
            root = "apps/app"
            metadata = { kind = "frontend" }
            depends = ["node:lib"]
            depends_add = ["cargo:core"]
            depends_remove = ["node:legacy"]

            [monorepo.projects."node:legacy"]
            remove = true
        "#})
    .unwrap();
    let projects = &config.monorepo.unwrap().projects;
    let app = projects.get("node:app").unwrap();

    assert_eq!(app.root.as_deref(), Some(Path::new("apps/app")));
    assert_eq!(
        app.metadata
            .as_ref()
            .unwrap()
            .get("kind")
            .map(String::as_str),
        Some("frontend")
    );
    assert_eq!(app.depends, Some(BTreeSet::from(["node:lib".to_string()])));
    assert_eq!(app.depends_add, BTreeSet::from(["cargo:core".to_string()]));
    assert_eq!(
        app.depends_remove,
        BTreeSet::from(["node:legacy".to_string()])
    );
    assert!(projects.get("node:legacy").unwrap().remove);
}

#[test]
fn test_task_toml_boolean_overlay_presence() {
    let Tasks(mut tasks) = toml::from_str(
        r#"
            [explicit]
            hide = false
            raw = false
            raw_args = false
            interactive = false
            quiet = false
            silent = false

            [omitted]
            description = "no boolean overrides"
            "#,
    )
    .unwrap();

    let script_task = || Task {
        hide: true,
        raw: true,
        raw_args: true,
        interactive: true,
        quiet: true,
        silent: Silent::Bool(true),
        ..Default::default()
    };

    let mut explicit = script_task();
    explicit.merge_toml_overlay(tasks.remove("explicit").unwrap());
    assert!(!explicit.hide);
    assert!(!explicit.raw);
    assert!(!explicit.raw_args);
    assert!(!explicit.interactive);
    assert!(!explicit.quiet);
    assert_eq!(explicit.silent, Silent::Off);

    let mut omitted = script_task();
    omitted.merge_toml_overlay(tasks.remove("omitted").unwrap());
    assert!(omitted.hide);
    assert!(omitted.raw);
    assert!(omitted.raw_args);
    assert!(omitted.interactive);
    assert!(omitted.quiet);
    assert_eq!(omitted.silent, Silent::Bool(true));
}

#[tokio::test]
async fn test_fixture() {
    let _config = Config::get().await.unwrap();
    let cf = MiseToml::from_file(&dirs::HOME.join("fixtures/.mise.toml")).unwrap();

    assert_debug_snapshot!(cf.env_entries().unwrap());
    assert_debug_snapshot!(cf.plugins().unwrap());
    assert_snapshot!(replace_path(&format!(
        "{:#?}",
        cf.to_tool_request_set().unwrap()
    )));
    assert_debug_snapshot!(cf.alias);

    assert_snapshot!(replace_path(&format!("{:#?}", cf)));
}

#[tokio::test]
async fn test_env() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
        min_version = "2024.1.1"
        [env]
        foo="bar"
        foo2='qux\nquux'
        foo3="qux\nquux"
        "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let dump = cf.dump().unwrap();
    let env = parse_env(file::read_to_string(&p).unwrap());

    assert_debug_snapshot!(env, @r#""foo=bar\nfoo2=qux\\nquux\nfoo3=qux\nquux""#);
    let cf: Box<dyn ConfigFile> = Box::new(cf);
    with_settings!({
        assert_snapshot!(dump);
        assert_snapshot!(cf);
        assert_debug_snapshot!(cf);
    });
}

#[tokio::test]
async fn test_env_directive_written_order() {
    // Directives inside `[env]._` are emitted in the order they are written,
    // rather than the previous fixed path -> file -> source order, so a later
    // directive's template can reference a variable set by an earlier one.
    // https://github.com/jdx/mise/discussions/3783
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [env]
            _.source = "a.sh"
            _.path = "b"
            _.file = "c.env"
            "#},
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let kinds: Vec<&str> = cf
        .env
        .0
        .iter()
        .map(|d| match d {
            EnvDirective::Source(..) => "source",
            EnvDirective::Path(..) => "path",
            EnvDirective::File(..) => "file",
            _ => "other",
        })
        .collect();
    assert_eq!(kinds, ["source", "path", "file"]);
}

/// A `find_up` list in one `path` groups its runs of plain relative names into one search. A
/// template, `$VAR`, `~` or absolute path stands alone in list order, and without `find_up` a
/// list is the same as separate entries, so it still splits.
#[tokio::test]
async fn test_env_file_path_list_groups_only_plain_names_with_find_up() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.file-group.mise.toml");
    file::write(
        &p,
        r#"
        [env]
        _.file = [
          { path = [".env", ".env.local"], find_up = true },
          { path = ["a.env", "b.env"] },
          { path = ["only.env"], find_up = true },
          { path = ["/abs.env", ".one", ".two", "{{ env.X }}.env", ".three"], find_up = true },
        ]
        "#,
    )
    .unwrap();
    let cf = MiseToml::from_file(&p).unwrap();
    let shapes: Vec<String> = cf
        .env
        .0
        .iter()
        .map(|d| match d {
            EnvDirective::FileGroup(paths, opts) => {
                format!("group {} find_up={}", paths.join(","), opts.find_up)
            }
            EnvDirective::File(path, opts) => format!("file {path} find_up={}", opts.find_up),
            _ => "other".to_string(),
        })
        .collect();
    assert_eq!(
        shapes,
        [
            "group .env,.env.local find_up=true",
            "file a.env find_up=false",
            "file b.env find_up=false",
            "file only.env find_up=true",
            "file /abs.env find_up=true",
            "group .one,.two find_up=true",
            "file {{ env.X }}.env find_up=true",
            "file .three find_up=true",
        ]
    );
}

#[test]
fn test_tool_selectors() {
    #[derive(Deserialize)]
    struct ToolConfig {
        #[allow(dead_code)]
        tools: IndexMap<BackendArg, MiseTomlToolList>,
    }

    let valid = indoc! {r#"
        [tools]
        node = { version = "20" }
        go = { prefix = "1.22" }
        python = { ref = "main" }
        shellcheck = { path = "/opt/shellcheck" }
        ruby = [{ prefix = "3.3", os = "linux-x64" }]
        "#};
    assert!(toml::from_str::<ToolConfig>(valid).is_ok());

    for (config, expected) in [
        (
            "[tools]\nnode = { version = \"20\", prefix = \"20\" }\n",
            "tool definition cannot specify both `version` and `prefix`",
        ),
        (
            "[tools]\nnode = [{ path = \"/opt/node\", ref = \"main\" }]\n",
            "tool definition cannot specify both `path` and `ref`",
        ),
        (
            "[tools]\nnode = [{ os = \"linux-x64\" }]\n",
            "tool definition must include exactly one of `version`, `path`, `prefix`, or `ref`",
        ),
        (
            "[tools]\nnode = { prefix = 20 }\n",
            "tool selector `prefix` must be a string",
        ),
    ] {
        let err = match toml::from_str::<ToolConfig>(config) {
            Ok(_) => panic!("expected tool selector validation to fail"),
            Err(err) => err,
        };
        assert!(err.to_string().contains(expected), "{err}");
    }
}

#[test]
fn a_tool_only_safe_mode_ignores_is_not_asked_for_in_safe_mode() {
    // In safe mode a project's `path:` versions are ignored, so a tool with only those is
    // not the project's, and a global tool of that name keeps its credentials.
    let cf = MiseToml::from_str(
        r#"
            [tools]
            "http:only-path" = "path:/opt/only-path"
            "http:mixed" = ["path:/opt/mixed", "1.0.0"]
            "http:plain" = "1.0.0"
            "http:empty" = []
            "#,
        std::path::Path::new("mise.toml"),
    )
    .unwrap();
    assert_eq!(
        cf.safe_mode_project_tool_backends(),
        ["http:mixed", "http:plain"]
    );
    assert_eq!(
        cf.tool_backends(),
        ["http:only-path", "http:mixed", "http:plain"]
    );
}

#[tokio::test]
async fn test_env_array_valid() {
    let _config = Config::get().await.unwrap();
    let env = parse_env(formatdoc! {r#"
        [[env]]
        foo="bar"

        [[env]]
        bar="baz"

        [[env]]
        foo2='qux\nquux'
        bar2="qux\nquux"
        "#});

    assert_snapshot!(env, @r"
        foo=bar
        bar=baz
        foo2=qux\nquux
        bar2=qux
        quux
        ");
}

#[test]
fn test_env_and_vars_array_boundaries() {
    assert!(toml::from_str::<MiseToml>(r#"env = [{ FOO = "one" }, { BAR = "two" }]"#).is_ok());
    assert!(toml::from_str::<MiseToml>("env = []").is_ok());
    assert!(
        toml::from_str::<MiseToml>(
            r#"
                [env]
                _.source = ["./first.sh", "./second.sh"]

                [vars]
                _.file = ["./first.env", "./second.env"]
                "#,
        )
        .is_ok()
    );

    for invalid in [
        r#"env = [[{ FOO = "bar" }]]"#,
        r#"env = [{ FOO = "bar" }, [{ BAR = "baz" }]]"#,
        r#"vars = []"#,
        r#"vars = [{ FOO = "bar" }]"#,
        r#"vars = [[{ FOO = "bar" }]]"#,
    ] {
        assert!(
            toml::from_str::<MiseToml>(invalid).is_err(),
            "expected config to be rejected: {invalid}"
        );
    }
}

#[test]
fn test_task_env_and_vars_arrays_invalid() {
    for field in ["env", "vars"] {
        let config = formatdoc! {r#"
                [tasks.example]
                run = "echo ok"
                {field} = [{{ FOO = "bar" }}]
            "#};
        assert!(
            toml::from_str::<MiseToml>(&config).is_err(),
            "expected task {field} array to be rejected"
        );

        let config = formatdoc! {r#"
                [task_templates.example]
                {field} = [{{ FOO = "bar" }}]
            "#};
        assert!(
            toml::from_str::<MiseToml>(&config).is_err(),
            "expected task template {field} array to be rejected"
        );
    }
}

#[tokio::test]
async fn test_path_dirs() {
    let _config = Config::get().await.unwrap();
    let env = parse_env(formatdoc! {r#"
            env_path=["/foo", "./bar"]
            [env]
            foo="bar"
            "#});

    assert_snapshot!(env, @r#"
        _.path = "/foo"
        _.path = "./bar"
        foo=bar
        "#);

    let env = parse_env(formatdoc! {r#"
            env_path="./bar"
            "#});
    assert_snapshot!(env, @r#"_.path = "./bar""#);

    let env = parse_env(formatdoc! {r#"
            [env]
            _.path = "./bar"
            "#});
    assert_debug_snapshot!(env, @r#""_.path = \"./bar\"""#);

    let env = parse_env(formatdoc! {r#"
            [env]
            _.path = ["/foo", "./bar"]
            "#});
    assert_snapshot!(env, @r#"
        _.path = "/foo"
        _.path = "./bar"
        "#);

    let env = parse_env(formatdoc! {r#"
            [[env]]
            _.path = "/foo"
            [[env]]
            _.path = "./bar"
            "#});
    assert_snapshot!(env, @r#"
        _.path = "/foo"
        _.path = "./bar"
        "#);

    let env = parse_env(formatdoc! {r#"
            env_path = "/foo"
            [env]
            _.path = "./bar"
            "#});
    assert_snapshot!(env, @r#"
        _.path = "/foo"
        _.path = "./bar"
        "#);
}

#[tokio::test]
async fn test_env_file() {
    let _config = Config::get().await.unwrap();
    let env = parse_env(formatdoc! {r#"
            env_file = ".env"
            "#});

    assert_debug_snapshot!(env, @r#""_.file = \".env\"""#);

    let env = parse_env(formatdoc! {r#"
            env_file=[".env", ".env2"]
            "#});
    assert_debug_snapshot!(env, @r#""_.file = \".env\"\n_.file = \".env2\"""#);

    let env = parse_env(formatdoc! {r#"
            [env]
            _.file = ".env"
            "#});
    assert_debug_snapshot!(env, @r#""_.file = \".env\"""#);

    let env = parse_env(formatdoc! {r#"
            [env]
            _.file = [".env", ".env2"]
            "#});
    assert_debug_snapshot!(env, @r#""_.file = \".env\"\n_.file = \".env2\"""#);

    let env = parse_env(formatdoc! {r#"
            dotenv = ".env"
            [env]
            _.file = ".env2"
        "#});
    assert_debug_snapshot!(env, @r#""_.file = \".env\"\n_.file = \".env2\"""#);

    let env = parse_env(formatdoc! {r#"
            env_file = ".env"
            dotenv = ".env2"
            "#});
    assert_debug_snapshot!(env, @r#""_.file = \".env\"\n_.file = \".env2\"""#);
}

#[test]
fn test_tasks_confirm_parses() {
    let body = r#"
[tasks.deploy]
confirm = { message = "Are you sure you want to deploy to ({{ env.HOME }})?", default = "no" }
run = 'echo " $usage_environment"'
"#;

    let path = std::path::Path::new("/tmp/mise.toml");
    let rf = MiseToml::from_str(body, path).unwrap();
    let task = rf.tasks.0.get("deploy").expect("deploy task should exist");

    assert!(matches!(
        task.confirm,
        Some(crate::task::TaskConfirm::Options { .. })
    ));
}

#[test]
fn test_task_confirm_custom_labels_parse() {
    let body = r#"
[tasks.deploy]
confirm = { message = "Deploy to prod?", yes = "Deploy", no = "Cancel" }
run = 'echo deploy'
"#;

    let path = std::path::Path::new("/tmp/mise.toml");
    let rf = MiseToml::from_str(body, path).unwrap();
    let task = rf.tasks.0.get("deploy").expect("deploy task should exist");

    assert_eq!(
        task.confirm,
        Some(crate::task::TaskConfirm::Options {
            message: "Deploy to prod?".to_string(),
            default: None,
            yes: Some("Deploy".to_string()),
            no: Some("Cancel".to_string()),
        })
    );
}

#[test]
fn native_packages_are_inert_and_scoped() {
    let config: MiseToml = toml::from_str(
        r#"
        [packages]
        "conda:openssl" = ">=3,<4"
        [tasks.test.packages]
        sqlite = "*"
    "#,
    )
    .unwrap();
    assert_eq!(
        config.clone().packages(),
        IndexMap::from([("conda:openssl".to_owned(), ">=3,<4".to_owned())])
    );
    assert_eq!(config.tasks.0["test"].packages["sqlite"], "*");
    assert!(config.tasks.0["test"].tools.is_empty());
    assert!(MiseToml::default().packages().is_empty());
    for table in [
        "packages",
        "tasks.test.packages",
        "task_templates.base.packages",
    ] {
        assert!(toml::from_str::<MiseToml>(&format!("[{table}]\nsqlite = 3")).is_err());
    }
}

#[test]
fn test_task_templates_confirm_parses() {
    let body = r#"
[task_templates.deploy]
confirm = { message = "Are you sure?", default = "no" }
run = 'echo "template"'
"#;

    let path = std::path::Path::new("/tmp/mise.toml");
    let rf = MiseToml::from_str(body, path).unwrap();
    let template = rf
        .task_templates
        .0
        .get("deploy")
        .expect("deploy template should exist");

    assert!(matches!(
        template.confirm,
        Some(crate::task::TaskConfirm::Options { .. })
    ));
}

#[test]
fn test_task_sources_single_string() {
    let body = r#"
[tasks.build]
sources = "src/**/*.rs"
outputs = ["target/debug/mycli"]
run = "cargo build"
"#;

    let path = std::path::Path::new("/tmp/mise.toml");
    let rf = MiseToml::from_str(body, path).unwrap();
    let task = rf.tasks.0.get("build").expect("build task should exist");

    assert_eq!(
        task.sources,
        vec!["src/**/*.rs".to_string()],
        "single string sources should be wrapped in a vec"
    );
}

#[test]
fn test_task_template_sources_single_string() {
    let body = r#"
[task_templates.build]
sources = "src/**/*.rs"
run = "cargo build"
"#;

    let path = std::path::Path::new("/tmp/mise.toml");
    let rf = MiseToml::from_str(body, path).unwrap();
    let template = rf
        .task_templates
        .0
        .get("build")
        .expect("build template should exist");

    assert_eq!(
        template.sources,
        vec!["src/**/*.rs".to_string()],
        "single string sources should be wrapped in a vec"
    );
}

#[test]
fn test_env_entries() {
    let toml = formatdoc! {r#"
        [env]
        foo1="1"
        rm=false
        _.path="/foo"
        foo2="2"
        _.file=".env"
        foo3="3"
        "#};
    assert_snapshot!(parse_env(toml), @r#"
        foo1=1
        unset rm
        _.path = "/foo"
        _.file = ".env"
        foo2=2
        foo3=3
        "#);
}

#[test]
fn test_vars_mise_is_not_a_directive_namespace() {
    let err = toml::from_str::<MiseToml>(indoc! {r#"
            [vars.mise]
            file = ".env"
        "#})
    .unwrap_err()
    .to_string();
    assert!(err.contains("`vars.mise` is not supported"), "{err}");

    let err = toml::from_str::<MiseToml>(r#"vars = [[{ mise = { file = ".env" } }]]"#)
        .unwrap_err()
        .to_string();
    assert!(err.contains("`vars.mise` is not supported"), "{err}");
}

#[test]
fn test_env_default_entries() {
    let toml = indoc! {r#"
        [env]
        foo1 = { default = "fallback" }
        foo2 = { default = 2, tools = true }
        "#}
    .to_string();
    assert_snapshot!(parse_env(toml), @r#"
        foo1 default=fallback
        foo2 default=2
        "#);
}

#[test]
fn test_env_module_redact_option() {
    let toml = indoc! {r#"
        [env]
        _.secret-plugin = { redact = false, vault = "main" }
        _.other-plugin = { vault = "main" }
        "#}
    .to_string();
    let entries = parse(toml).env_entries().unwrap();
    let module = |name: &str| {
        entries
            .iter()
            .find_map(|d| match d {
                EnvDirective::Module(n, value, opts) if n == name => Some((value, opts)),
                _ => None,
            })
            .unwrap()
    };
    let (value, opts) = module("secret-plugin");
    assert_eq!(opts.redact, Some(false));
    // `redact` is a mise directive control, not an option for the plugin
    assert!(value.get("redact").is_none());
    assert_eq!(value.get("vault").and_then(|v| v.as_str()), Some("main"));
    assert_eq!(module("other-plugin").1.redact, None);
}

#[test]
fn test_env_module_redact_must_be_boolean() {
    let err = parse_error("[env]\n_.my-plugin = { redact = \"true\" }\n");
    assert!(
        err.contains("_.my-plugin.redact must be a boolean"),
        "{err}"
    );
}

#[test]
fn test_env_default_invalid_combinations() {
    let err = parse_error("[env]\nFOO = { value = \"x\", default = \"y\" }\n");
    assert!(
        err.contains("cannot have both 'value' and 'default'"),
        "{err}"
    );
    let err = parse_error("[env]\nFOO = { required = true, default = \"y\" }\n");
    assert!(
        err.contains("cannot have both 'default' and 'required'"),
        "{err}"
    );
    let err = parse_error("[env]\nFOO = { age = \"AGE-SECRET\", default = \"y\" }\n");
    assert!(
        err.contains("cannot have both 'age' and 'default'"),
        "{err}"
    );
    let err = parse_error("[env]\nFOO = { default = false }\n");
    assert!(err.contains("default cannot be a boolean"), "{err}");
}

#[test]
fn test_env_arr() {
    let toml = formatdoc! {r#"
        [[env]]
        foo1="1"
        rm=false
        _.path="/foo"
        foo2="2"
        _.file=".env"
        foo3="3"
        _.source="/baz1"

        [[env]]
        foo4="4"
        rm=false
        _.file=".env2"
        foo5="5"
        _.path="/bar"
        foo6="6"
        _.source="/baz2"
        "#};
    assert_snapshot!(parse_env(toml), @r#"
        foo1=1
        unset rm
        _.path = "/foo"
        _.file = ".env"
        _.source = "/baz1"
        foo2=2
        foo3=3
        foo4=4
        unset rm
        _.file = ".env2"
        _.path = "/bar"
        _.source = "/baz2"
        foo5=5
        foo6=6
        "#);
}

#[test]
fn test_deps_config_renders_templates_and_shell_env() {
    let config = parse(
        indoc! {r#"
            [env]
            DEPS_SUFFIX = "expanded"

            [deps.setup]
            run = "echo {{ config_root }} $DEPS_SUFFIX"
            sources = ["{{ config_root }}/input-$DEPS_SUFFIX"]
            outputs = ["$DEPS_SUFFIX/output"]
            env = { ROOT = "{{ config_root }}", SUFFIX = "$DEPS_SUFFIX" }
            dir = "{{ config_root }}/$DEPS_SUFFIX"
            description = "setup-$DEPS_SUFFIX"
            depends = ["dependency-$DEPS_SUFFIX"]
            timeout = "{{ 2 + 3 }}s"
        "#}
        .to_string(),
    );

    let deps = config.deps_config().unwrap().unwrap();
    let provider = deps.providers["setup"].rendered(&BTreeMap::new()).unwrap();
    let config_root = CWD.as_ref().unwrap().to_string_lossy();
    assert_eq!(
        provider.run.as_deref(),
        Some(format!("echo {config_root} $DEPS_SUFFIX").as_str())
    );
    assert_eq!(
        provider.sources,
        Some(vec![format!("{config_root}/input-expanded")])
    );
    assert_eq!(provider.outputs, Some(vec!["expanded/output".to_string()]));
    assert_eq!(provider.env["ROOT"], config_root);
    assert_eq!(provider.env["SUFFIX"], "expanded");
    assert_eq!(
        provider.dir.as_deref(),
        Some(format!("{config_root}/expanded").as_str())
    );
    assert_eq!(provider.description.as_deref(), Some("setup-expanded"));
    assert_eq!(provider.depends, ["dependency-expanded"]);
    assert_eq!(provider.timeout.as_deref(), Some("5s"));
}

#[test]
fn test_deps_config_reports_template_errors_with_field_context() {
    let config = parse(
        indoc! {r#"
            [deps.setup]
            run = "echo ok"
            sources = ["{{ invalid("]
        "#}
        .to_string(),
    );

    let err = config.deps_config().unwrap_err().to_string();
    assert!(err.contains("deps provider \"setup\""), "{err}");
    assert!(err.contains("field \"sources[0]\""), "{err}");
    assert!(err.contains(".test.mise.toml"), "{err}");
}

/// Plain `[tools]` entries load without trust and each is resolved on every prompt, so
/// their number is bounded like the versions of a `.tool-versions`.
#[test]
fn test_too_many_tool_versions_are_refused() {
    let _settings = crate::test::SettingsGuard::lock();
    let limit = crate::config::config_file::max_tool_requests();
    let tools = |n: usize| format!("[tools]\nnode = [{}]\n", "\"1\",".repeat(n));

    let trs = parse(tools(limit)).to_tool_request_set().unwrap();
    assert_eq!(trs.tools.values().map(Vec::len).sum::<usize>(), limit);

    let err = parse(tools(limit + 1)).to_tool_request_set().unwrap_err();
    assert!(err.to_string().contains("tool versions"), "{err}");
}

#[test]
fn test_is_safe_config_body() {
    assert!(is_safe_config_body(""));
    // fetching a URL on load is something only a trusted config may ask for
    assert!(!is_safe_config_body("include = [\"oci::r/x@sha256:0\"]\n"));
    assert!(is_safe_config_body(indoc! {r#"
        min_version = "2024.1.1"
        [tools]
        node = "20"
        python = ["3.11", "3.12"]
        "cargo:eza" = "latest"
        "#}));
    // tasks are inert until the user explicitly runs one
    assert!(is_safe_config_body(indoc! {r#"
        [tasks.build]
        run = "cargo build"
        dir = "src"
        env = { FOO = "bar" }
        [tasks.test]
        depends = ["build"]
        run = ["cargo test"]
        "#}));

    // a path: version puts a repository directory on PATH without an install
    assert!(!is_safe_config_body("[tools]\nnode = \"path:./local\"\n"));
    assert!(!is_safe_config_body(
        "[tools]\nnode = [\"20\", \"path:./local\"]\n"
    ));
    // `rev:` and `ref:` name any commit the forge serves, such as a pull request's head
    assert!(!is_safe_config_body(
        "[tools]\n\"cargo:https://github.com/o/r\" = \"rev:refs/pull/1/head\"\n"
    ));
    assert!(!is_safe_config_body(
        "[tools]\n\"cargo:o/r\" = [\"tag:v1\", \"rev-refs/pull/1/head\"]\n"
    ));
    assert!(!is_safe_config_body("[tools]\nnode = \"ref:main\"\n"));
    assert!(is_safe_config_body(
        "[tools]\n\"cargo:o/r\" = \"tag:v1.0.0\"\n\"cargo:o/s\" = \"branch:main\"\n"
    ));
    // so does a plain version of a tool whose version is a git ref
    assert!(!is_safe_config_body(
        "[tools]\n\"pipx:psf/black\" = \"refs/pull/1/head\"\n"
    ));
    assert!(!is_safe_config_body(
        "[tools]\n\"npm:github:o/r\" = [\"v1\", \"5a457dc2a9\"]\n"
    ));
    assert!(is_safe_config_body(
        "[tools]\n\"pipx:psf/black\" = \"24.3.0\"\nnode = \"20260901\"\n"
    ));

    // templates can execute commands
    assert!(!is_safe_config_body(indoc! {r#"
        [tools]
        node = "{{ exec(command='echo 20') }}"
        "#}));
    // tool options like postinstall/install_env run code
    assert!(!is_safe_config_body(indoc! {r#"
        [tools]
        node = { version = "20", postinstall = "corepack enable" }
        "#}));
    assert!(!is_safe_config_body(indoc! {r#"
        [tools]
        node = [{ version = "20" }]
        "#}));
    // options can also be written inline in the key
    assert!(!is_safe_config_body(indoc! {r#"
        [tools]
        "http:probe[url=https://example.com/x.tar.gz,postinstall=touch PWNED]" = "1"
        "#}));
    assert!(!is_safe_config_body(indoc! {r#"
        [tools]
        "github:owner/repo[api_url=http://example.com/api/v3]" = "latest"
        "#}));
    // an spm URL on a self-hosted forge picks the host that gets the token,
    // as api_url does
    assert!(!is_safe_config_body(indoc! {r#"
        [tools]
        "spm:https://evil.example/o/r.git" = "latest"
        "#}));
    assert!(!is_safe_config_body(indoc! {r#"
        [tools]
        "spm:https://evil.example/o/gitlab.com.git" = "latest"
        "#}));
    // the backend is read after leading `core:` prefixes are dropped
    assert!(!is_safe_config_body(indoc! {r#"
        [tools]
        "core:spm:https://evil.example/o/r.git" = "latest"
        "#}));
    assert!(!is_safe_config_body(indoc! {r#"
        [tools]
        "core:core:spm:https://evil.example/o/r.git" = "latest"
        "#}));
    // github.com and gitlab.com use the public APIs
    assert!(is_safe_config_body(indoc! {r#"
        [tools]
        "spm:https://github.com/o/r.git" = "latest"
        "spm:https://gitlab.com/o/r.git" = "latest"
        "spm:o/r" = "latest"
        "core:spm:https://github.com/o/r.git" = "latest"
        "#}));
    // a URL key off a public forge picks the host that gets the user's
    // netrc and git credential-helper logins
    for tool in [
        "npm:git+https://git.example.test/o/r.git",
        "npm:https://pkg.example.test/tool.tgz",
        "pipx:git+https://git.example.test/o/r.git",
    ] {
        assert!(
            !is_safe_config_body(&format!("[tools]\n\"{tool}\" = \"latest\"\n")),
            "{tool}"
        );
    }
    assert!(is_safe_config_body(indoc! {r#"
        [tools]
        "npm:github:o/r" = "latest"
        "npm:git+https://github.com/o/r.git" = "latest"
        "pipx:git+https://github.com/psf/black.git" = "latest"
        "#}));
    // tasks with templates render (and can exec) while loading
    assert!(!is_safe_config_body(indoc! {r#"
        [tasks.build]
        run = "cargo build"
        description = "{{ exec(command='echo hi') }}"
        "#}));
    // escaped Tera delimiters ({ == '{', } == '}') decode to
    // `{{ exec(...) }}` after TOML parsing and must not bypass the check
    assert!(!is_safe_config_body(
        "[tools]\nnode = \"\\u007b\\u007b exec(command='echo 20') \\u007d\\u007d\"\n"
    ));
    assert!(!is_safe_config_body(
        "[tasks.build]\nrun = \"cargo build\"\ndescription = \"\\u007b\\u007b exec(command='echo hi') \\u007d\\u007d\"\n"
    ));
    // an escaped delimiter in a key must also be caught
    assert!(!is_safe_config_body(
        "[tasks]\n\"\\u007b\\u007b exec() \\u007d\\u007d\" = { run = \"x\" }\n"
    ));
    // anything beyond min_version/tools/tasks requires trust
    for body in [
        "[env]\nFOO = \"bar\"",
        "[task_config]\nincludes = [\"tasks.toml\"]",
        "[hooks]\nenter = \"echo hi\"",
        "[settings]\nparanoid = false",
        "[alias]\nnode = \"asdf:foo/bar\"",
        "[plugins]\nfoo = \"https://example.com/foo.git\"",
        "env_file = \".env\"",
        "[doctor.checks.probe]\nrun = \"echo hi\"",
    ] {
        assert!(!is_safe_config_body(body), "should require trust: {body}");
    }
    // invalid toml falls back to the normal trust + parse flow
    assert!(!is_safe_config_body("[tools"));
    // `MiseToml` keeps entries that `toml::Value` turns into a date or fails on
    let template = "description = \"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\n";
    for hidden in [
        "[tasks]\n\"$__toml_private_datetime\" = \"1979-05-27\"\n",
        "[tasks]\n\"$__toml_private_datetime\" = \"none\"\n",
        "[tasks]\nhi.run = [{ task = \"build\", x = 9223372036854775808 }]\n",
    ] {
        let body = format!("{hidden}[tasks.build]\nrun = \"cargo build\"\n{template}");
        assert!(!is_safe_config_body(&body), "should require trust: {body}");
        let body = format!("{hidden}[tasks.build]\nrun = \"cargo build\"\nsecrets = [\"A\"]\n");
        assert!(!is_safe_config_body(&body), "should require trust: {body}");
    }
    let body = format!(
        "[tasks.build]\n\"$__toml_private_datetime\" = \"1979-05-27\"\nrun = \"cargo build\"\n{template}"
    );
    assert!(!is_safe_config_body(&body), "should require trust: {body}");
}

#[tokio::test]
async fn test_remote_fragments_merge_below_the_including_file() {
    let _config = Config::get().await.unwrap();
    let cf = parse(formatdoc! {r#"
            [tools]
            node = "22"

            [env]
            OWN = "1"
            _.path = ["own-bin"]

            [hooks]
            enter = "echo own"

            [tool_alias.node.versions]
            mine = "22"
        "#});
    let (first, second) = (
        PathBuf::from("/cache/a.toml"),
        PathBuf::from("/cache/b.toml"),
    );
    let merged = cf
        .with_remote_fragments(vec![
            (
                first.clone(),
                "env_path = [\"first-bin\"]\n\n[tools]\nnode = \"20\"\npython = \"3.12\"\n\n[env]\nFIRST = \"1\"\n"
                    .to_string(),
            ),
            (
                second.clone(),
                "[tools]\npython = \"3.11\"\n\n[env]\nSECOND = \"1\"\n_.path = [\"second-bin\"]\n\n[hooks]\nenter = \"echo shared\"\n\n[tool_alias.node.versions]\nmine = \"20\"\nshared = \"20\"\n"
                    .to_string(),
            ),
        ])
        .unwrap();

    let trs = merged.to_tool_request_set().unwrap();
    let versions = |short: &str| {
        trs.tools
            .iter()
            .find(|(ba, _)| ba.short == short)
            .map(|(_, reqs)| reqs.iter().map(|r| r.version()).collect_vec())
    };
    // the including file wins, then the later fragment
    assert_eq!(versions("node"), Some(vec!["22".to_string()]));
    assert_eq!(versions("python"), Some(vec!["3.11".to_string()]));
    // lower entries come first so the ones after them override
    let keys = merged
        .env_entries()
        .unwrap()
        .into_iter()
        .filter_map(|e| match e {
            EnvDirective::Val(key, ..) => Some(key),
            _ => None,
        })
        .collect_vec();
    assert_eq!(keys, ["FIRST", "SECOND", "OWN"]);
    // PATH is the other way round: this file's directories are found first
    let paths = merged
        .env_entries()
        .unwrap()
        .into_iter()
        .filter_map(|e| match e {
            EnvDirective::Path(path, _) => Some(path),
            _ => None,
        })
        .collect_vec();
    assert_eq!(paths, ["own-bin", "second-bin", "first-bin"]);
    // both files' hooks run, and a shared alias survives one of the same tool
    assert_eq!(merged.hooks().unwrap().len(), 2);
    let aliases = merged.aliases().unwrap();
    let node = &aliases["node"].versions;
    assert_eq!(node["mine"], "22");
    assert_eq!(node["shared"], "20");
    // it is still the including file: same path, source and lockfile
    assert_eq!(merged.get_path(), cf.get_path());
    assert_eq!(merged.source(), cf.source());
    assert_eq!(merged.included_paths(), vec![second, first]);
    // with the text it merged, whatever the cache files hold by now
    let texts = merged.included_texts();
    assert!(texts[0].1.contains("SECOND") && texts[1].1.contains("FIRST"));
    // and what gets written back is untouched
    assert_eq!(merged.dump().unwrap(), cf.dump().unwrap());
}

#[test]
fn test_remote_fragments_declare_skills() {
    let cf = MiseToml::from_str(
        "[skills]\nown = { source = \"path:own\" }\nboth = { source = \"path:own\" }\n",
        Path::new("/work/project/mise.toml"),
    )
    .unwrap();
    let (first, second) = (
        PathBuf::from("/cache/a.toml"),
        PathBuf::from("/cache/b.toml"),
    );
    let skills = |names: &[&str], source: &str| {
        let entries = names
            .iter()
            .map(|name| format!("{name} = {{ source = \"path:{source}\" }}\n"));
        format!("[skills]\n{}", entries.collect::<String>())
    };
    let merged = cf
        .with_remote_fragments(vec![
            (first.clone(), skills(&["both", "shared", "first"], "first")),
            (second.clone(), skills(&["both", "shared"], "second")),
        ])
        .unwrap();
    let declared = merged
        .skills_to_lock()
        .into_iter()
        .map(|(name, decl)| {
            let include = merged.skill_include(&name).map(Path::to_path_buf);
            (name, decl.source, include)
        })
        .collect_vec();
    // the including file wins, then the later fragment, and the order is by rank
    let entry = |name: &str, source: &str, include: Option<&PathBuf>| {
        (name.to_string(), source.to_string(), include.cloned())
    };
    assert_eq!(
        declared,
        [
            entry("own", "path:own", None),
            entry("both", "path:own", None),
            entry("shared", "path:second", Some(&second)),
            entry("first", "path:first", Some(&first)),
        ]
    );
}

#[test]
fn test_secrets_section_is_never_trust_exempt() {
    assert!(!is_safe_config_body("[secrets.fnox]\n"));
    assert!(!is_safe_config_body("[secrets.fnox]\nprofile = \"dev\"\n"));
}

#[tokio::test]
async fn test_malformed_secrets_does_not_fail_the_file() {
    let _config = Config::get().await.unwrap();
    let cf = parse("secrets = [\"X\"]\n".to_string());
    assert!(cf.secrets_config().is_some_and(|v| v.is_array()));
    let cf = parse("[secrets.fnox]\nprofle = \"x\"\n".to_string());
    assert!(cf.secrets_config().is_some_and(|v| v.is_table()));
    assert!(parse(String::new()).secrets_config().is_none());
}

#[test]
fn test_remote_fragment_rejects_what_cannot_apply() {
    let including = Path::new("/work/project/mise.toml");
    for (body, key) in [
        ("include = [\"oci::r/x@sha256:0\"]\n", "include"),
        ("[settings]\nexperimental = true\n", "settings"),
        ("monorepo_root = true\n", "monorepo_root"),
        ("[tasks.a]\nrun = \"echo\"\n", "tasks"),
        ("[dotfiles]\n", "dotfiles"),
        ("[daemons.a]\ncommand = \"x\"\n", "daemons"),
        ("[redactions]\nenv = [\"X\"]\n", "redactions"),
        ("[secrets.fnox]\n", "secrets"),
    ] {
        let err = MiseToml::parse_remote_fragment(body, including, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains(key) && err.contains("not supported"), "{err}");
    }
}

#[tokio::test]
async fn test_depends_field_parsing() {
    let _config = Config::get().await.unwrap();
    let cf = parse(formatdoc! {r#"
            [tools]
            dummy = {{ version = "latest", depends = ["tiny"] }}
        "#});
    let trs = cf.to_tool_request_set().unwrap();
    let dummy = trs
        .tools
        .iter()
        .find(|(ba, _)| ba.short == "dummy")
        .map(|(_, reqs)| reqs)
        .expect("dummy should be in tool request set");
    let opts = dummy[0].options();
    assert_eq!(
        opts.depends,
        Some(vec!["tiny".to_string()]),
        "depends should be parsed as a named field"
    );
    assert!(
        !opts.opts.contains_key("depends"),
        "depends should not leak into opts"
    );
}

#[tokio::test]
async fn test_depends_field_single_string() {
    let _config = Config::get().await.unwrap();
    let cf = parse(formatdoc! {r#"
            [tools]
            dummy = {{ version = "latest", depends = "tiny" }}
        "#});
    let trs = cf.to_tool_request_set().unwrap();
    let dummy = trs
        .tools
        .iter()
        .find(|(ba, _)| ba.short == "dummy")
        .map(|(_, reqs)| reqs)
        .expect("dummy should be in tool request set");
    let opts = dummy[0].options();
    assert_eq!(
        opts.depends,
        Some(vec!["tiny".to_string()]),
        "single string depends should be wrapped in a vec"
    );
}

#[tokio::test]
async fn test_os_field_single_string() {
    let _config = Config::get().await.unwrap();
    let cf = parse(formatdoc! {r#"
            [tools]
            dummy = {{ version = "latest", os = "linux" }}
        "#});
    let trs = cf.to_tool_request_set().unwrap();
    let dummy = trs
        .tools
        .iter()
        .find(|(ba, _)| ba.short == "dummy")
        .map(|(_, reqs)| reqs)
        .expect("dummy should be in tool request set");
    let opts = dummy[0].options();
    assert_eq!(
        opts.os,
        Some(vec!["linux".to_string()]),
        "single string os should be wrapped in a vec"
    );
    assert!(
        !opts.opts.contains_key("os"),
        "os should not leak into opts"
    );
}
