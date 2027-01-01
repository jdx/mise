use super::*;
use crate::task::RunEntry;
use std::collections::BTreeSet;

#[test]
fn test_resolve_task_template_tracks_definition_sources() -> Result<()> {
    let project_root = PathBuf::from("/workspace/packages/app");
    let template_source = PathBuf::from("/workspace/mise.toml");
    let defaults_source = PathBuf::from("/workspace/mise.local.toml");
    let mut definitions = TaskDefinitions::default();
    definitions.templates.insert(
        "build-template".to_string(),
        SourcedTaskTemplate {
            template: TaskTemplate {
                run: vec![RunEntry::Script("echo build".to_string())],
                ..Default::default()
            },
            source: template_source.clone(),
        },
    );
    definitions.workspace_defaults = Some(WorkspaceTaskDefaults {
        project_roots: BTreeSet::from([project_root.clone()]),
        tasks: IndexMap::from([(
            "build".to_string(),
            SourcedTaskTemplate {
                template: TaskTemplate {
                    description: "default description".to_string(),
                    ..Default::default()
                },
                source: defaults_source.clone(),
            },
        )]),
        created: None,
    });
    let primary_source = project_root.join("mise.toml");
    let mut task = Task {
        name: "build".to_string(),
        extends: Some("build-template".to_string()),
        config_source: primary_source.clone(),
        config_root: Some(project_root),
        ..Default::default()
    };

    resolve_task_template(&mut task, &definitions)?;

    assert_eq!(
        task.config_sources(),
        vec![
            primary_source.as_path(),
            template_source.as_path(),
            defaults_source.as_path(),
        ]
    );
    Ok(())
}

#[test]
fn test_task_config_rust_cache_is_a_default() {
    let rust_default = Some(TaskRustCacheConfig::default());
    let mut inherited = Task::default();
    apply_task_config_rust_cache_default(&mut inherited, &rust_default);
    assert_eq!(inherited.rust_cache, rust_default);

    let mut disabled = Task {
        rust_cache: Some(TaskRustCacheConfig { enabled: false }),
        ..Default::default()
    };
    apply_task_config_rust_cache_default(&mut disabled, &rust_default);
    assert_eq!(
        disabled.rust_cache,
        Some(TaskRustCacheConfig { enabled: false })
    );
}

#[test]
fn test_expand_task_inputs_supports_nested_groups() -> Result<()> {
    let task_inputs = ResolvedTaskInputs {
        input_groups: IndexMap::from([
            (
                "shared".to_string(),
                (
                    vec![
                        "Cargo.toml".to_string(),
                        "src/**/*.rs".to_string(),
                        "\\!important.txt".to_string(),
                    ],
                    PathBuf::from("/workspace"),
                    false,
                ),
            ),
            (
                "production".to_string(),
                (
                    vec![
                        "@group:shared".to_string(),
                        "!src/**/*_test.rs".to_string(),
                        "src/**/*.rs".to_string(),
                    ],
                    PathBuf::from("/project"),
                    false,
                ),
            ),
        ]),
        ..Default::default()
    };
    let root = Path::new("/workspace");

    assert_eq!(
        expand_task_inputs(
            &["local.txt".to_string(), "@group:production".to_string()],
            &task_inputs,
            root,
            "build",
            &mut vec![],
            false,
        )?,
        vec![
            "local.txt",
            "/workspace/Cargo.toml",
            "/workspace/src/**/*.rs",
            "/workspace/!important.txt",
            "!/project/src/**/*_test.rs",
            "/project/src/**/*.rs",
        ]
    );
    Ok(())
}

#[test]
fn test_expand_task_inputs_rejects_unknown_and_cyclic_groups() {
    let task_inputs = ResolvedTaskInputs {
        input_groups: IndexMap::from([
            (
                "a".to_string(),
                (
                    vec!["@group:b".to_string()],
                    PathBuf::from("/workspace"),
                    false,
                ),
            ),
            (
                "b".to_string(),
                (
                    vec!["@group:a".to_string()],
                    PathBuf::from("/workspace"),
                    false,
                ),
            ),
        ]),
        ..Default::default()
    };

    let unknown = expand_task_inputs(
        &["@group:missing".to_string()],
        &task_inputs,
        Path::new("/workspace"),
        "build",
        &mut vec![],
        false,
    )
    .unwrap_err();
    assert!(
        unknown
            .to_string()
            .contains("undefined input group \"missing\"")
    );

    let cycle = expand_task_inputs(
        &["@group:a".to_string()],
        &task_inputs,
        Path::new("/workspace"),
        "build",
        &mut vec![],
        false,
    )
    .unwrap_err();
    assert!(cycle.to_string().contains("a -> b -> a"));
}

#[test]
fn test_created_tasks_need_the_setting_and_something_to_run() {
    let defaults = |toml: &str| {
        toml::from_str::<mise_config::monorepo::MonorepoConfig>(toml)
            .unwrap()
            .task_defaults
    };
    let roots = || vec![PathBuf::from("/workspace/app")];

    // Nobody who leaves the setting out pays for finding the config roots.
    let off =
        defaults("[task_defaults.a]\nrun = 'a'\n[task_defaults.b]\ncreate = false\nrun = 'b'");
    assert!(created_tasks(&off, || panic!("roots were looked up")).is_none());

    let on = defaults(
        "[task_defaults.a]\ncreate = true\nrun = 'a'\n\
         [task_defaults.idle]\ncreate = true\nsources = ['x']\n\
         [task_defaults.group]\ncreate = true\ndepends = ['a']",
    );
    let created = created_tasks(&on, roots).unwrap();
    assert_eq!(created.names, ["a", "group"]);
    assert!(created.roots.contains(Path::new("/workspace/app")));
}
