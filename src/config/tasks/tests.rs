use super::*;
use std::fs;
use tempfile::TempDir;

#[tokio::test]
async fn test_load_task_file_supports_per_task_vars() -> Result<()> {
    let config = Config::reset().await?;
    let temp_dir = TempDir::new()?;
    let tasks_toml = temp_dir.path().join("tasks.toml");
    fs::write(
        &tasks_toml,
        r#"
[build]
description = "{{vars.target}}"
run = "echo build"
vars = { target = "linux" }
"#,
    )?;

    let tasks = load_task_file(
        &config,
        &tasks_toml,
        temp_dir.path(),
        &ResolvedTaskConfig::default(),
        &TaskDefinitions::default(),
        TaskFileLoad {
            monorepo_cf: None,
            rendered_file_tasks: None,
            global: false,
        },
    )
    .await?;
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "build");
    assert_eq!(tasks[0].description, "linux");
    assert!(tasks[0].file.is_none());
    assert_eq!(
        tasks[0].declaration_snapshot(),
        Some((&tasks_toml, blake3::hash(&fs::read(&tasks_toml)?)))
    );
    Ok(())
}
