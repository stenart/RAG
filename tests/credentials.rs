//! Exercise config and CLI behavior without touching a user's credential store.
use std::fs;
#[cfg(target_os = "linux")]
use std::{
    io::Write,
    process::{Command, Stdio},
};

use anyhow::Result;
use rust_rag::Rag;
use tempfile::tempdir;

#[test]
fn listing_describes_settable_targets_without_accessing_secrets() -> Result<()> {
    let dir = tempdir()?;
    let config = dir.path().join("rag.toml");
    fs::write(
        &config,
        r#"
[providers.lab]
base_url = "https://models.invalid/v1"
api_key_keyring = "work"
[providers.conversation]
base_url = "https://conversation.invalid/v1"
api_key_env = "TEST_SECRET"
[providers.insecure]
base_url = "http://insecure.invalid/v1"
api_key_keyring = "work"
[embeddings]
provider = "lab"
model = "embed"
[chat]
provider = "conversation"
model = "chat"
[reranker]
provider = "insecure"
model = "rank"
"#,
    )?;
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_rust-rag"))
            .arg("--config")
            .arg(&config)
            .env("RUST_RAG_MERGE_CONFIG", "0")
            .env("TEST_SECRET", "must-stay-private")
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/nonexistent-rust-rag-test/bus",
            )
            .args(args)
            .output()
    };
    let plain = run(&["credential"])?;
    assert!(
        plain.status.success(),
        "{}",
        String::from_utf8_lossy(&plain.stderr)
    );
    let text = String::from_utf8(plain.stdout)?;
    assert!(text.contains("provider.lab") && text.contains("embeddings"));
    assert!(text.contains("credential set"));
    assert!(!text.contains("must-stay-private"));
    let output = run(&["--json", "credential", "list"])?;
    assert!(output.status.success());
    let list: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert!(!list.to_string().contains("must-stay-private"));
    assert_eq!(list["errors"], serde_json::json!([]));
    let targets = list["credentials"].as_array().unwrap();
    for (name, source, settable) in [
        ("provider.openai", "env", false),
        ("provider.claude", "env", false),
        ("provider.lab", "keyring", true),
        ("provider.conversation", "env", false),
        ("provider.insecure", "keyring", false),
        ("embeddings", "keyring", true),
        ("chat", "env", false),
        ("reranker", "keyring", false),
    ] {
        let target = targets
            .iter()
            .find(|t| t["target"] == name)
            .unwrap_or_else(|| panic!("missing credential target {name}"));
        assert_eq!(target["source"], source, "{name}");
        assert_eq!(target["settable"], settable, "{name}");
    }
    Ok(())
}

#[test]
fn explicit_key_sources_are_exclusive_and_loaded_only_for_model_calls() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("rag.toml");
    fs::write(&path, "[providers.lab]\napi_key_keyring='no-url'")?;
    assert!(Rag::open(&path).is_err());
    for model in ["embeddings", "reranker", "chat"] {
        for settings in [
            "api_key_keyring = ' '",
            "api_key_keyring = 'work'\napi_key_env = 'MODEL_TOKEN'",
            "api_key_env = ''",
        ] {
            fs::write(
                &path,
                format!(
                    "[providers.lab]\nbase_url='https://models.invalid/v1'\n{settings}\n[{model}]\nprovider='lab'\nmodel='test'"
                ),
            )?;
            assert!(Rag::open(&path).is_err());
        }
    }

    fs::write(dir.path().join("test.md"), "asteroid")?;
    fs::write(
        &path,
        r#"
[providers.lab]
base_url = "https://models.invalid/v1"
api_key_keyring = "work"
[embeddings]
provider = "lab"
[reranker]
provider = "lab"
[chat]
provider = "lab"
"#,
    )?;
    // Local operations must never require the shared provider's store.
    let rag = Rag::open(&path)?;
    assert_eq!(rag.index(Default::default())?.updated, 1);
    assert_eq!(rag.search("asteroid", None)?.len(), 1);
    assert!(rag.status()?.settings_match);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn unavailable_secret_service_fails_closed_and_does_not_save_a_file() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("rag.toml");
    let config =
        "[providers.lab]\nbase_url='https://invalid.example/v1'\napi_key_keyring='example'";
    fs::write(&path, config)?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-rag"))
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent-rust-rag-test/bus",
        )
        .env("RUST_RAG_MERGE_CONFIG", "0")
        .env("RUST_RAG_CONFIG", "rag.toml")
        .args(["--json", "credential", "set", "provider.lab", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"private-test-value\n")?;
    let out = child.wait_with_output()?;
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("OS password store") && !error.contains("private-test-value"));
    assert_eq!(fs::read_to_string(path)?, config);
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}
