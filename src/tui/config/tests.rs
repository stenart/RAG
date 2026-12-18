use std::fs;

use crossterm::event::KeyCode::*;
use ratatui::{Terminal, backend::TestBackend};

use super::*;

fn fixture(text: &str) -> (tempfile::TempDir, Editor) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rag.toml");
    fs::write(&path, text).unwrap();
    let editor = Editor::open(Some(&path)).unwrap();
    (dir, editor)
}

fn press(editor: &mut Editor, code: KeyCode) -> bool {
    editor.key(KeyEvent::from(code))
}

fn ctrl(editor: &mut Editor, ch: char) -> bool {
    editor.key(KeyEvent::new(Char(ch), KeyModifiers::CONTROL))
}

#[test]
fn edit_keeps_other_settings_comments_and_quoting() {
    let original = "# title\n[chat] # section\n# field\n'model' = 'old'  # keep\n";
    let edited = file::set(original, "chat.model", Some("'new'")).unwrap();
    assert_eq!(edited, original.replace("'old'", "'new'"));
    let edited = file::set(&edited, "plugins.wiki.credentials.pat.env", Some("'PAT'")).unwrap();
    let parsed = toml::from_str::<toml::Table>(&edited).unwrap();
    assert_eq!(
        parsed["plugins"]["wiki"]["credentials"]["pat"]["env"].as_str(),
        Some("PAT")
    );
    assert!(file::set(original, "chat.model", Some("'x'\n[ask]\nverify=true")).is_err());
    let cleared = file::set(original, "chat.model", None).unwrap();
    assert!(!cleared.contains("'old'"));
    assert!(cleared.contains("[chat] # section"));
}

#[test]
fn overrides_and_provider_inheritance_have_layer_provenance() {
    let layers = vec![
        (
            "/shared/rag.toml".into(),
            r#"
[providers.lab]
base_url = "https://a.example/v1"
api_key_env = "LAB_TOKEN"
context_limit = 8000
tokenizer_source = "remote"
tokenize_endpoint = "/tokenize"
"#
            .into(),
        ),
        (
            "/project/rag.toml".into(),
            r#"
[providers.lab]
base_url = "https://b.example/v1"
[chat]
provider = "lab"
model = "local"
"#
            .into(),
        ),
    ];
    let (rows, error) = fields::rows(&layers, 1, None);
    assert_eq!(error, None);
    let row = |path| rows.iter().find(|r| r.path == path).unwrap();
    let context = row("chat.context_limit");
    assert!(context.local.is_none());
    assert_eq!(context.effective, "8000");
    assert!(context.origin.contains("providers.lab.context_limit"));
    assert!(context.origin.contains("Layer 1"));
    assert_eq!(row("chat.tokenizer_source").effective, "\"remote\"");
    assert!(row("providers.lab.base_url").origin.contains("Layer 2"));
    assert!(
        !row("providers.lab.api_key_env")
            .effective
            .contains("LAB_TOKEN")
    );
    assert!(row("providers.openai.base_url").origin.contains("Built-in"));
}

#[test]
fn preview_requires_explicit_save_and_preserves_line_endings() {
    let old = "# keep\r\ncontext_limit = 100 # keep\r\n";
    let (_dir, mut editor) = fixture(old);
    let path = editor.stack.current().file.clone();
    editor.selected = editor
        .rows
        .iter()
        .position(|r| r.path == "context_limit")
        .unwrap();
    press(&mut editor, Enter);
    ctrl(&mut editor, 'u');
    editor.paste("9000");
    press(&mut editor, Enter);
    assert!(editor.dirty());
    ctrl(&mut editor, 's');
    assert!(editor.mode == Mode::Review, "{}", editor.notice);
    assert!(
        editor
            .diff
            .iter()
            .any(|s| s.starts_with('+') && s.contains("9000"))
    );
    editor.paste("y");
    ctrl(&mut editor, 'y');
    press(&mut editor, Enter);
    assert_eq!(fs::read_to_string(&path).unwrap(), old);
    press(&mut editor, Char('y'));
    assert!(!editor.dirty(), "{}", editor.notice);
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        old.replace("100", "9000")
    );
}

#[test]
fn malformed_toml_can_be_repaired_and_changes_on_disk_abort_save() {
    let (_dir, mut editor) = fixture("invalid = ");
    assert!(editor.error);
    press(&mut editor, F(4));
    ctrl(&mut editor, 'u');
    editor.paste("context_limit = 0");
    ctrl(&mut editor, 's');
    assert!(editor.error && editor.mode == Mode::Raw);
    ctrl(&mut editor, 'u');
    editor.paste("context_limit = 4096");
    ctrl(&mut editor, 's');
    assert!(editor.mode == Mode::Review);
    let path = editor.stack.current().file.clone();
    fs::write(&path, "# another editor\n").unwrap();
    press(&mut editor, Char('y'));
    assert!(editor.error && editor.notice.contains("changed on disk"));
    assert_eq!(fs::read_to_string(path).unwrap(), "# another editor\n");
    press(&mut editor, Esc);
    assert!(!ctrl(&mut editor, 'c'));
    assert!(editor.mode == Mode::Discard);
    assert!(press(&mut editor, Char('y')));
}

#[test]
fn forms_create_provider_source_and_credential_references() {
    let (_dir, mut editor) = fixture("");
    let mut terminal = Terminal::new(TestBackend::new(70, 20)).unwrap();
    let mut render = |editor: &Editor| {
        terminal
            .draw(|frame| editor.draw(frame, frame.area()))
            .unwrap();
    };
    for (command, name, key, value) in [
        (
            'p',
            "lab",
            "providers.lab.base_url",
            "'https://host.example/v1'",
        ),
        ('i', "docs", "plugins.docs.plugin", "'confluence'"),
        ('k', "pat", "plugins.docs.credentials.pat.env", "'DOCS_PAT'"),
    ] {
        press(&mut editor, Char(command));
        render(&editor);
        editor.paste(name);
        press(&mut editor, Enter);
        assert!(
            editor
                .row()
                .path
                .starts_with(key.rsplit_once('.').unwrap().0)
        );
        editor.selected = editor.rows.iter().position(|r| r.path == key).unwrap();
        press(&mut editor, Enter);
        ctrl(&mut editor, 'u');
        editor.paste(value);
        render(&editor);
        press(&mut editor, Enter);
        render(&editor);
        assert_eq!(editor.row().path, key);
        assert!(editor.row().local.is_some());
    }
    press(&mut editor, F(4));
    render(&editor);
    press(&mut editor, Esc);
    assert!(!press(&mut editor, Esc));
    render(&editor);
}
