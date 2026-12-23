use super::*;
use crate::cursor::{AddButtonKind, CursorTarget};
use crate::picker::{PickerItem, PickerState};
use crate::render::PickerKind;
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

/// Offers no choice `20260901` for the tool `filtered`, so its full version moves up one place.
struct Versions;

#[async_trait::async_trait]
impl VersionProvider for Versions {
    async fn latest_version(&self, tool: &str) -> Option<String> {
        let version = match tool {
            "filtered" => "20260901.1",
            _ => "24.4.1",
        };
        Some(version.to_string())
    }

    fn offers(&self, tool: &str, choice: &str) -> bool {
        (tool, choice) != ("filtered", "20260901")
    }
}

/// An editor whose `[tools]` holds `filtered = "latest"`, and the index of that section.
fn editor_with_versions() -> (InteractiveConfig, usize) {
    let mut editor = InteractiveConfig::new(PathBuf::from("mise.toml"))
        .with_version_provider(Box::new(Versions));
    editor.doc = TomlDocument::parse("[tools]\nfiltered = \"latest\"\n").unwrap();
    let tools = editor
        .doc
        .sections
        .iter()
        .position(|s| s.name == "tools")
        .unwrap();
    editor.doc.sections[tools].expanded = true;
    (editor, tools)
}

/// Adds `tool` through the tool picker, which opens its version choices.
async fn pick_tool(editor: &mut InteractiveConfig, tools: usize, tool: &str) {
    let picker = PickerState::new(vec![PickerItem::new(tool)]);
    editor.mode = Mode::Picker(PickerKind::Tool(tools), Box::new(picker));
    editor.handle_picker_key(Key::Enter).await.unwrap();
}

/// The version choice that is selected.
fn selected_version(editor: &InteractiveConfig) -> &str {
    match &editor.mode {
        Mode::VersionSelect(select) => select.current(),
        _ => panic!("no version choices are open"),
    }
}

fn block_on<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(future)
}

#[test]
fn a_version_confirmed_for_an_existing_tool_sets_the_precision_for_the_next() {
    block_on(async {
        let (mut editor, tools) = editor_with_versions();
        editor
            .cursor
            .goto(&editor.doc, &CursorTarget::Entry(tools, 0));
        editor.handle_enter().await.unwrap();
        assert_eq!(selected_version(&editor), "latest");
        editor.handle_version_select_key(Key::ArrowRight).unwrap();
        assert_eq!(selected_version(&editor), "20260901.1");
        editor.handle_version_select_key(Key::Enter).unwrap();

        pick_tool(&mut editor, tools, "other").await;
        assert_eq!(selected_version(&editor), "24.4");
    });
}

#[test]
fn a_version_confirmed_for_an_added_tool_sets_the_precision_for_the_next() {
    block_on(async {
        let (mut editor, tools) = editor_with_versions();
        editor.preferred_specificity = 1;
        pick_tool(&mut editor, tools, "filtered").await;
        // `20260901` is left out: the next more precise choice, not `latest`
        assert_eq!(selected_version(&editor), "20260901.1");
        editor.handle_version_select_key(Key::Enter).unwrap();

        pick_tool(&mut editor, tools, "other").await;
        assert_eq!(selected_version(&editor), "24.4");

        // more precise than any version: the full one, not the custom entry
        editor.preferred_specificity = 9;
        pick_tool(&mut editor, tools, "other").await;
        assert_eq!(selected_version(&editor), "24.4.1");
    });
}
