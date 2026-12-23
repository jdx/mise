use super::*;
use crate::cursor::{AddButtonKind, CursorTarget};
use console::Key;

/// Run "Load .env" on the `[env]` section of `editor`, entering `file`.
fn load_dotenv(editor: &mut InteractiveConfig, file: &str) {
    let env_idx = editor
        .doc
        .sections
        .iter()
        .position(|s| s.name == "env")
        .unwrap();
    editor.doc.sections[env_idx].expanded = true;
    editor.cursor.goto(
        &editor.doc,
        &CursorTarget::AddButton(AddButtonKind::EnvDotenv(env_idx)),
    );
    editor.apply_new_key(file.to_string());
}

#[test]
fn load_dotenv_writes_underscore_file() {
    let mut editor = InteractiveConfig::new(PathBuf::from("mise.toml"));
    load_dotenv(&mut editor, ".env");

    let output = editor.doc.to_toml();
    assert!(
        output.contains("_.file") || output.contains("[env._]"),
        "Load .env should write the `_` key: {output}"
    );
    assert!(output.contains(".env"), "{output}");
    assert!(
        !output.contains("mise"),
        "Load .env should not write the deprecated env.mise table: {output}"
    );
}

#[test]
fn load_dotenv_keeps_existing_underscore_entry_and_undoes() {
    let mut editor = InteractiveConfig::new(PathBuf::from("mise.toml"));
    editor.doc = TomlDocument::parse("[env]\n_.source = \"a.sh\"\n").unwrap();
    load_dotenv(&mut editor, ".env");

    let output = editor.doc.to_toml();
    assert!(
        output.contains(".env") && output.contains("a.sh"),
        "Load .env should keep the existing source: {output}"
    );

    editor.undo();
    let output = editor.doc.to_toml();
    assert!(
        output.contains("a.sh") && !output.contains(".env"),
        "Undo should remove only the loaded file: {output}"
    );
}

#[test]
fn save_writes_nothing_when_the_check_before_it_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mise.toml");
    let mut editor =
        InteractiveConfig::new(path.clone()).before_save(|_| Err(io::Error::other("refused")));
    editor.doc.modified = true;
    assert!(!editor.save().unwrap());
    assert!(!path.exists());
    assert!(editor.doc.modified);
}

#[test]
fn a_refused_save_keeps_the_editor_open_with_the_edits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mise.toml");
    let mut editor =
        InteractiveConfig::new(path.clone()).before_save(|_| Err(io::Error::other("refused")));
    editor.doc = TomlDocument::parse("[env]\nA = \"1\"\n").unwrap();
    editor.doc.modified = true;
    editor.mode = Mode::ConfirmQuit;
    assert!(
        editor
            .handle_confirm_quit_key(Key::Char('y'))
            .unwrap()
            .is_none()
    );
    assert!(matches!(editor.mode, Mode::Navigate));
    assert!(editor.doc.to_toml().contains("A = \"1\""));
    assert!(!path.exists());
}

#[test]
fn save_writes_to_the_file_the_check_approved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mise.toml");
    let approved = dir.path().join("approved.toml");
    let to = approved.clone();
    let mut editor = InteractiveConfig::new(path.clone()).before_save(move |_| Ok(to.clone()));
    editor.save().unwrap();
    assert!(approved.exists());
    assert!(!path.exists());
}

#[test]
fn preferred_precision_does_not_depend_on_choices_left_out() {
    let choices = |list: &[&str]| list.iter().map(|c| c.to_string()).collect::<Vec<_>>();
    // `20260901` is not offered here, so the full version moves to its place
    let filtered = choices(&["latest", "20260901.1", "other..."]);
    let all = choices(&["latest", "24", "24.4", "24.4.1", "other..."]);

    let mut editor = InteractiveConfig::new(PathBuf::from("mise.toml"));
    editor.doc = TomlDocument::parse("[tools]\na = \"latest\"\n").unwrap();
    let tools = editor
        .doc
        .sections
        .iter()
        .position(|s| s.name == "tools")
        .unwrap();
    assert_eq!(editor.preferred_choice(&all), 0);

    let mut select =
        crate::render::VersionSelectState::new("a".to_string(), filtered.clone(), tools, 0);
    select.selected = 1;
    editor.mode = Mode::VersionSelect(select);
    editor.handle_version_select_key(Key::Enter).unwrap();
    assert!(editor.doc.to_toml().contains("a = \"20260901.1\""));
    assert_eq!(all[editor.preferred_choice(&all)], "24.4");

    // a precision that is left out leads to the next one, not to `latest` or the custom entry
    editor.preferred_specificity = 1;
    assert_eq!(filtered[editor.preferred_choice(&filtered)], "20260901.1");
    editor.preferred_specificity = 9;
    assert_eq!(all[editor.preferred_choice(&all)], "24.4.1");
}
