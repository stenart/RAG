use super::*;
use clap::Parser;
use ratatui::backend::TestBackend;
use serde_json::json;

fn action(name: &str) -> Form {
    Form::actions()
        .into_iter()
        .find(|f| f.name == name)
        .unwrap_or_else(|| panic!("missing {name}"))
}

fn app() -> App {
    App::new(&Cli::try_parse_from(["rust-rag", "tui"]).unwrap())
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn draw(app: &mut App, width: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, 20)).unwrap();
    terminal.draw(|frame| view::draw(frame, app)).unwrap();
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect()
}

#[test]
fn every_command_has_a_valid_invocation() {
    let expected = [
        "init",
        "config-path",
        "config validate",
        "config generate",
        "doctor",
        "trust status",
        "trust grant",
        "trust revoke",
        "cache stats",
        "cache clear",
        "credential list",
        "credential set",
        "credential check",
        "credential delete",
        "plugins list",
        "plugins inspect",
        "plugins approve",
        "plugins revoke",
        "opencode install",
        "opencode status",
        "watch",
        "snapshot",
        "index",
        "search",
        "context",
        "fit",
        "ask",
        "status",
    ];
    let actions = Form::actions();
    assert!(
        !actions
            .iter()
            .any(|a| a.name == "tui" || a.name.starts_with("help"))
    );
    for name in expected {
        let mut form = action(name);
        for f in &mut form.fields {
            if f.required {
                f.paste("--example with a space");
            }
        }
        form.validate().unwrap();
        let req = form.request();
        let args = ["rust-rag", "--json"]
            .into_iter()
            .chain(name.split_ascii_whitespace())
            .chain(req.args.iter().map(String::as_str));
        Cli::try_parse_from(args).unwrap_or_else(|e| panic!("{name} failed: {e}"));
    }
}

#[test]
fn session_overrides_retain_paths_and_repeated_roots() {
    let cli = Cli::try_parse_from([
        "rust-rag",
        "--config=path with spaces",
        "--root=src",
        "--root=docs",
        "--require-trust",
        "--tokenizer=model.json",
        "--database=-db",
        "--trace",
        "tui",
    ])
    .unwrap();
    let args = Form::session(&cli).args();
    for arg in [
        "--config=path with spaces",
        "--root=src",
        "--root=docs",
        "--require-trust",
        "--tokenizer=model.json",
        "--database=-db",
        "--trace",
    ] {
        assert!(args.contains(&arg.to_string()), "missing {arg}");
    }
}

#[test]
fn headless_navigation_unicode_and_choice_controls() {
    use KeyCode::*;
    let mut app = app();
    for (i, section) in GROUPS.iter().enumerate() {
        app.key(key(Char((b'1' + i as u8) as char)));
        assert!(draw(&mut app, 70).contains(section));
        assert_eq!(app.section, i);
    }
    app.key(key(Char('2')));
    app.key(key(Enter));
    let Screen::Form(form) = &mut app.screen else {
        panic!()
    };
    assert_eq!(form.name, "ask");
    form.fields[0].paste("-資料");
    form.key(key(Left), &[]);
    form.key(key(Backspace), &[]);
    form.key(key(Tab), &[]);
    form.key(key(Char('4')), &[]);
    form.key(key(Tab), &[]);
    form.key(key(Right), &[]);
    let req = form.request();
    assert!(req.args.contains(&"--top-k=4".to_owned()));
    assert!(req.args.iter().any(|s| s.starts_with("--citations=")));
    assert_eq!(req.args.last().unwrap(), "-料");
    app.key(key(Esc));
    assert!(draw(&mut app, 40).contains("Resize"));
    app.key(key(Enter));
    assert!(matches!(app.screen, Screen::Menu));
}

#[test]
fn secrets_never_reach_the_screen_or_command_line() {
    let mut app = app();
    let mut form = action("credential set");
    form.fields[0].paste("chat");
    form.key(key(KeyCode::Tab), &[]);
    form.fields[form.focus].paste("test-sensitive-key\n");
    app.screen = Screen::Form(form);
    let shown = draw(&mut app, 90);
    assert!(shown.contains("hidden") && !shown.contains("test-sensitive-key"));
    app.key(key(KeyCode::Enter));
    assert!(!draw(&mut app, 90).contains("test-sensitive-key"));
    let Screen::Confirm(mut form) = app.screen else {
        panic!()
    };
    let req = form.request();
    assert_eq!(req.args, ["--stdin", "--", "chat"]);
    assert_eq!(req.input.unwrap().as_str(), "test-sensitive-key");
    assert!(form.value("secret").is_none());
}

#[test]
fn permission_review_requires_the_full_view_and_an_explicit_key() {
    use KeyCode::*;
    let mut app = app();
    app.screen = Screen::Report(Report {
        name: "plugins inspect".into(),
        success: true,
        output: Output {
            data: json!({"review": "HTTP GET /allowed\n".repeat(30), "settings_keys":["scope"], "digest":"a".repeat(64), "name":"demo", "permissions":{}}),
            ..Output::default()
        },
        raw: false,
        review: true,
        scroll: 0,
        bottom: false,
    });
    let text = draw(&mut app, 80);
    assert!(text.contains("HTTP GET /allowed"));
    app.key(key(Char('y')));
    assert!(matches!(app.screen, Screen::Report(_)));
    app.key(key(End));
    let text = draw(&mut app, 80);
    assert!(text.contains("Review digest") && text.contains("scope"));
    assert!(text.contains("y approve"));
    app.key(KeyEvent::new_with_kind(
        Char('y'),
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    assert!(matches!(app.screen, Screen::Report(_)));
    app.key(key(Char('j')));
    app.key(key(Char('y')));
    assert!(matches!(app.screen, Screen::Report(_)));
}

#[test]
fn remote_output_is_inert() {
    assert_eq!(view::clean("x\u{1b}[3J\u{202e}y"), "x�[3J�y");
}
