//! Editing and saving the document: aliases, shell aliases, `save`.

use super::*;
use test_log::test;

/// `save()` has to replace the config file, not rewrite it in place.
///
/// An in-place `O_TRUNC` write is not atomic. A second mise process can read the
/// file while it is truncated and conclude no tools are configured, and because
/// `O_TRUNC` only shortens the file at open time, a shorter write landing on a
/// longer one leaves the previous tail attached — which is invalid TOML and breaks
/// every later mise command. Replacing through a rename makes the update
/// all-or-nothing for concurrent readers, so assert the file is genuinely swapped.
#[test]
fn save_replaces_the_config_file_rather_than_rewriting_in_place() {
    use std::os::unix::fs::MetadataExt;

    let temp = tempfile::tempdir().unwrap();
    let p = temp.path().join("config.toml");
    file::write(&p, "[tools]\nclaude = \"latest\"\n").unwrap();
    let before = std::fs::metadata(&p).unwrap().ino();

    let cf = MiseToml::from_file(&p).unwrap();
    cf.save().unwrap();

    let after = std::fs::metadata(&p).unwrap().ino();
    assert_ne!(
        before, after,
        "save() rewrote the config in place, so a concurrent reader can observe a torn file"
    );
}

/// The editable document is read lazily. If the file can no longer be read
/// by then (here it has grown past the size limit), an edit must fail
/// rather than start from an empty document that `save` writes back.
#[tokio::test]
async fn test_edit_fails_when_the_file_can_no_longer_be_read() {
    let _config = Config::get().await.unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("mise.toml");
    file::write(&p, "[tools]\nnode = \"22\"\n").unwrap();
    let mut cf = MiseToml::from_file(&p).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&p)
        .unwrap()
        .set_len(file::CONFIG_FILE_LIMIT + 1)
        .unwrap();

    let err = cf
        .set_backend_alias(&"node".into(), "npm:node")
        .unwrap_err();
    assert!(format!("{err:#}").contains("larger than 16 MiB"), "{err:#}");
    assert!(cf.save().is_err());
    assert_eq!(
        std::fs::metadata(&p).unwrap().len(),
        file::CONFIG_FILE_LIMIT + 1
    );

    // A config that does not exist yet still starts from an empty document.
    let missing = MiseToml::init(&tmp.path().join("new.toml"));
    assert_eq!(missing.dump().unwrap(), "");
}

#[tokio::test]
async fn test_set_alias() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [tool_alias.node.versions]
            16 = "16.0.0"
            18 = "18.0.0"
        "#},
    )
    .unwrap();
    let mut cf = MiseToml::from_file(&p).unwrap();
    let node = "node".into();
    let python = "python".into();
    cf.set_alias(&node, "18", "18.0.1").unwrap();
    cf.set_alias(&node, "20", "20.0.0").unwrap();
    cf.set_alias(&python, "3.10", "3.10.0").unwrap();

    assert_debug_snapshot!(cf.tool_alias);
    let cf: Box<dyn ConfigFile> = Box::new(cf);
    assert_snapshot!(cf);
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_remove_alias() {
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".test.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [alias.node.versions]
            16 = "16.0.0"
            18 = "18.0.0"

            [alias.python.versions]
            "3.10" = "3.10.0"
            "#},
    )
    .unwrap();
    let mut cf = MiseToml::from_file(&p).unwrap();
    let node = "node".into();
    let python = "python".into();
    cf.remove_alias(&node, "16").unwrap();
    cf.remove_alias(&python, "3.10").unwrap();

    assert_debug_snapshot!(cf.alias);
    let cf: Box<dyn ConfigFile> = Box::new(cf);
    assert_snapshot!(cf.dump().unwrap());
    assert_snapshot!(cf);
    assert_debug_snapshot!(cf);
    file::remove_file(&p).unwrap();
}

/// An edit that takes a file over the bound is refused before anything is written, so the
/// file stays one that loads.
#[test]
fn test_save_refuses_a_file_that_would_not_load() {
    let _settings = crate::test::SettingsGuard::lock();
    let limit = crate::config::config_file::max_tool_requests();
    let cfg = parse(format!("[tools]\nnode = [{}]\n", "\"1\",".repeat(limit)));
    let python: Arc<BackendArg> = Arc::new("python".into());
    let request = ToolRequest::new_version_for_test(python.clone(), "3", ToolSource::Unknown);
    cfg.replace_versions(&python, vec![request]).unwrap();
    let err = cfg.save().unwrap_err();
    assert!(err.to_string().contains("1001 tool versions"), "{err}");
}

#[tokio::test]
async fn test_set_alias_preserves_comments() {
    // https://github.com/jdx/mise/discussions/4797
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".alias-comments.mise.toml");
    let node: BackendArg = "node".into();
    let contents = formatdoc! {r#"
            [tool_alias.{node}.versions]
            # keep this comment
            lts = "20" # keep me
            "#};
    file::write(&p, contents).unwrap();
    let mut cf = MiseToml::from_file(&p).unwrap();
    cf.set_alias(&node, "lts", "22").unwrap();

    let dump = cf.dump().unwrap();
    assert!(
        dump.contains("# keep this comment"),
        "comment above the alias should survive: {dump}"
    );
    assert!(
        dump.contains(r#"lts = "22" # keep me"#),
        "comment after the alias should survive: {dump}"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_set_shell_alias_preserves_comments() {
    // https://github.com/jdx/mise/discussions/4797
    let _config = Config::get().await.unwrap();
    let p = CWD.as_ref().unwrap().join(".shell-alias.mise.toml");
    file::write(
        &p,
        formatdoc! {r#"
            [shell_alias]
            # keep this comment
            ll = "ls -l" # keep me
            "#},
    )
    .unwrap();
    let mut cf = MiseToml::from_file(&p).unwrap();
    cf.set_shell_alias("ll", "ls -la").unwrap();

    let dump = cf.dump().unwrap();
    assert!(
        dump.contains("# keep this comment"),
        "comment above the shell alias should survive: {dump}"
    );
    assert!(
        dump.contains(r#"ll = "ls -la" # keep me"#),
        "comment after the shell alias should survive: {dump}"
    );
    file::remove_file(&p).unwrap();
}

#[tokio::test]
async fn test_edit_alias_in_inline_tables() {
    let _config = Config::get().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".test.mise.toml");
    file::write(
        &path,
        r#"
tool_alias = { deploy = { os = ["linux"] }, node = { versions = { lts = "22", old = "18" } } }
"#,
    )
    .unwrap();
    let mut cf = MiseToml::from_file(&path).unwrap();
    cf.remove_alias(&"node".into(), "old").unwrap();
    let toml = cf.dump().unwrap();
    assert!(toml.contains("lts") && !toml.contains("old"), "{toml}");
    cf.remove_backend_alias(&"deploy".into()).unwrap();
    let toml = cf.dump().unwrap();
    assert!(!toml.contains("deploy"), "{toml}");
    cf.remove_alias(&"node".into(), "lts").unwrap();
    assert!(!cf.dump().unwrap().contains("tool_alias"));
}
