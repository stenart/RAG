//! Exercise config discovery through child processes with private user profiles.
//! Windows Known Folders cannot be safely redirected by changing HOME.
#![cfg(unix)]

use std::{
    fs,
    path::PathBuf,
    process::Command,
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tiny_http::{Response, Server};

struct Fixture {
    _temp: TempDir,
    home: PathBuf,
    project: PathBuf,
    user: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempdir()?;
        let root = temp.path().canonicalize()?;
        let project = root.join("project");
        let home = root.join("home");
        let user = if cfg!(target_os = "macos") {
            home.join("Library/Application Support/rust-rag/rag.toml")
        } else {
            home.join("xdg/rust-rag/rag.toml")
        };
        fs::create_dir_all(user.parent().unwrap())?;
        fs::create_dir(&project)?;
        fs::write(project.join("notes.md"), "Turnstile")?;
        Ok(Self {
            _temp: temp,
            home,
            project,
            user,
        })
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rust-rag"));
        cmd.current_dir(&self.project)
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join("xdg"))
            .env("CHAT_TEST_KEY", "fake-test-key")
            .arg("--json");
        cmd
    }

    fn run(&self, args: &[&str]) -> Result<Value> {
        success(self.cli().args(args))
    }

    fn grant_and_index(&self) -> Result<()> {
        assert_eq!(self.run(&["trust", "grant"])?["trusted"], true);
        assert_eq!(self.run(&["index"])?["updated"], 1);
        Ok(())
    }

    fn ask(&self, server: &Server, auth: Option<&str>) -> Result<()> {
        thread::scope(|scope| {
            let client = scope.spawn(|| self.run(&["ask", "Turnstile"]));
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut requests = 0;
            while !client.is_finished() {
                assert!(Instant::now() < deadline, "timed out waiting for ask");
                if let Some(mut req) = server.recv_timeout(Duration::from_millis(20))? {
                    assert_eq!(req.url(), "/v1/chat/completions");
                    let header = req
                        .headers()
                        .iter()
                        .find(|h| h.field.equiv("Authorization"));
                    assert_eq!(header.map(|h| h.value.as_str()), auth);
                    let body: Value = serde_json::from_reader(req.as_reader())?;
                    assert_eq!(body["model"], "shared-chat");
                    requests += 1;
                    let reply = json!({"choices":[{"message":{"content":"OK [1]"}}]});
                    req.respond(Response::from_string(reply.to_string()))?;
                }
            }
            assert_eq!(client.join().unwrap()?["answer"], "OK [1]");
            assert_eq!(requests, 1);
            Ok(())
        })
    }
}

fn success(cmd: &mut Command) -> Result<Value> {
    let output = cmd.output()?;
    assert!(
        output.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn ask_inherits_user_model_and_project_window_unless_merging_is_disabled() -> Result<()> {
    let p = Fixture::new()?;
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr();
    fs::write(
        &p.user,
        format!(
            r#"
[providers.answer]
base_url = "http://{addr}/v1"
api_key_env = "CHAT_TEST_KEY"
[chat]
provider = "answer"
model = "shared-chat"
context_limit = 1
"#
        ),
    )?;
    // The local table overrides only the small user window.
    let project = p.project.join("rag.toml");
    fs::write(&project, "timeout_seconds=5\n[chat]\ncontext_limit=2048")?;
    let paths = p.run(&["config-path"])?;
    assert_eq!(paths["config"], json!(project));
    assert_eq!(paths["requires_trust"], true);
    assert_eq!(paths["configs"], json!([p.user, project]));
    p.grant_and_index()?;
    p.ask(&server, Some("Bearer fake-test-key"))?;

    // Pin the project explicitly to test the opt-out independently of trust.
    let mut cli = p.cli();
    cli.env("RUST_RAG_MERGE_CONFIG", "0")
        .args(["--config", "rag.toml"]);
    assert_eq!(
        success(cli.arg("config-path"))?["configs"],
        json!([project])
    );
    let output = p
        .cli()
        .env("RUST_RAG_MERGE_CONFIG", "0")
        .args(["--config", "rag.toml", "ask", "Turnstile"])
        .output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("chat.model"));
    assert!(server.try_recv()?.is_none());
    Ok(())
}

#[test]
fn paths_keep_their_origin_arrays_replace_and_all_configs_are_excluded() -> Result<()> {
    let p = Fixture::new()?;
    let profile = p.user.parent().unwrap();
    fs::write(
        &p.user,
        r#"
[paths]
roots = ["nonexistent"]
tokenizer = "tokens.json"
database = "data/user.sqlite3"
[files]
exclude = ["**/*.md"]
"#,
    )?;
    fs::write(
        profile.join("tokens.json"),
        include_bytes!("../examples/tokenizer.json"),
    )?;
    // Scan both directories so leaking either TOML or the tokenizer changes the plan.
    fs::write(
        p.project.join("rag.toml"),
        "[paths]\nroots = ['.', '../home']\n[files]\nexclude = []",
    )?;
    p.grant_and_index()?;
    assert_eq!(
        p.run(&["index", "--dry-run"])?["files"],
        json!([p.project.join("notes.md")])
    );
    assert!(profile.join("data/user.sqlite3").is_file());
    assert!(!p.project.join("data").exists());
    Ok(())
}

#[test]
fn trust_tracks_inherited_settings_including_pinned_opencode_calls() -> Result<()> {
    let p = Fixture::new()?;
    fs::write(&p.user, "[chat]\nprovider='openai'\nmodel='first'")?;
    fs::write(p.project.join("rag.toml"), "[paths]\nroots=['notes.md']")?;
    let approved = p.run(&["trust", "grant"])?;
    let pinned = ["--config", "rag.toml", "--require-trust", "trust", "status"];
    assert_eq!(p.run(&pinned)?["revision"], approved["revision"]);
    fs::write(&p.user, "[chat]\nprovider='openai'\nmodel='second'")?;
    assert_eq!(p.run(&pinned)?["trusted"], false);
    assert_eq!(p.run(&["trust", "status"])?["trusted"], false);
    assert!(!p.cli().arg("index").output()?.status.success());
    assert!(!p.project.join(".rust-rag").exists());
    let updated = p.run(&["trust", "grant"])?;
    assert_ne!(updated["revision"], approved["revision"]);
    assert_eq!(p.run(&pinned)?["trusted"], true);
    // The same model can now use a different credential through its provider.
    fs::write(
        &p.user,
        "[chat]\nprovider='openai'\nmodel='second'\n[providers.openai]\napi_key_keyring='work'",
    )?;
    assert_eq!(p.run(&pinned)?["trusted"], false);
    assert_eq!(p.run(&["trust", "status"])?["trusted"], false);
    Ok(())
}

#[test]
fn explicit_config_replaces_project_but_keeps_user_defaults() -> Result<()> {
    let p = Fixture::new()?;
    fs::write(&p.user, "[paths]\ndatabase='shared.sqlite3'")?;
    fs::write(p.project.join("rag.toml"), "[invalid")?;
    let alternate = p.project.join("manual.toml");
    fs::write(&alternate, "[paths]\nroots=['notes.md']")?;
    let status = p.run(&["--config", "manual.toml", "status"])?;
    let env = success(p.cli().env("RUST_RAG_CONFIG", &alternate).arg("status"))?;
    assert_eq!(env, status);
    assert_eq!(
        status["database"],
        json!(p.user.with_file_name("shared.sqlite3"))
    );
    let chosen = p.run(&["--config", "manual.toml", "config-path"])?;
    assert_eq!(chosen["configs"], json!([p.user, alternate]));
    assert_eq!(chosen["requires_trust"], false);
    fs::write(&p.user, "[invalid")?;
    assert!(
        !p.cli()
            .args(["-c", "manual.toml", "status"])
            .output()?
            .status
            .success()
    );
    success(
        p.cli()
            .env("RUST_RAG_MERGE_CONFIG", "0")
            .args(["-c", "manual.toml", "status"]),
    )?;
    Ok(())
}

#[test]
fn changing_chat_endpoint_does_not_forward_an_inherited_key() -> Result<()> {
    let p = Fixture::new()?;
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr();
    fs::write(
        &p.user,
        format!(
            "[providers.answer]\nbase_url='http://{addr}/other'\napi_key_env='CHAT_TEST_KEY'\n[chat]\nprovider='answer'\nmodel='shared-chat'"
        ),
    )?;
    fs::write(
        p.project.join("rag.toml"),
        format!("timeout_seconds=5\n[providers.answer]\nbase_url='http://{addr}/v1'"),
    )?;
    p.grant_and_index()?;
    p.ask(&server, None)
}

#[test]
fn explicit_credential_source_replaces_inherited_keyring_setting() -> Result<()> {
    let p = Fixture::new()?;
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr();
    fs::write(
        &p.user,
        format!(
            "[providers.answer]\nbase_url='http://{addr}/v1'\napi_key_keyring='unused'\n[chat]\nprovider='answer'\nmodel='shared-chat'"
        ),
    )?;
    fs::write(
        p.project.join("rag.toml"),
        "timeout_seconds=5\n[providers.answer]\napi_key_env='CHAT_TEST_KEY'",
    )?;
    p.grant_and_index()?;
    p.ask(&server, Some("Bearer fake-test-key"))
}

#[test]
#[cfg(feature = "confluence")]
fn confluence_url_override_clears_the_inherited_pat_source() -> Result<()> {
    let p = Fixture::new()?;
    fs::write(
        &p.user,
        "[confluence]\nenabled=true\nbase_url='https://wiki.example.org'\nspaces=['ENG']\napi_key_env='WIKI_PAT'",
    )?;
    let config = p.project.join("rag.toml");
    fs::write(
        &config,
        "[confluence]\nbase_url='https://other.example.org'",
    )?;
    let out = p.cli().args(["config", "validate"]).output()?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("confluence.api_key_env"));
    fs::write(
        &config,
        "[confluence]\nbase_url='https://other.example.org'\napi_key_keyring='separate-wiki'",
    )?;
    p.run(&["config", "validate"])?;
    Ok(())
}

#[test]
fn disabling_merging_restores_single_file_init_and_grant_scope() -> Result<()> {
    let p = Fixture::new()?;
    fs::write(&p.user, "[chat]\nprovider='openai'\nmodel='shared'")?;
    let single = |args: &[&str]| success(p.cli().env("RUST_RAG_MERGE_CONFIG", "OFF").args(args));
    single(&["init"])?;
    let project = p.project.join("rag.toml");
    let full: toml::Table = toml::from_str(&fs::read_to_string(&project)?)?;
    assert!(full.contains_key("chat"));
    assert_eq!(single(&["config-path"])?["configs"], json!([project]));
    assert_eq!(single(&["trust", "grant"])?["trusted"], true);
    assert_eq!(p.run(&["trust", "status"])?["trusted"], false);
    assert_eq!(single(&["trust", "status"])?["trusted"], true);
    let invalid = p
        .cli()
        .env("RUST_RAG_MERGE_CONFIG", "typo")
        .arg("config-path")
        .output()?;
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("RUST_RAG_MERGE_CONFIG"));
    Ok(())
}
