//! Redirect per-user paths in child processes. Windows Known Folders cannot
//! safely be redirected by changing HOME in a test.
#![cfg(unix)]
use std::{
    fs,
    os::unix::fs::symlink,
    path::Path,
    process::{Command, Output},
};

use anyhow::Result;
use serde_json::Value;
use tempfile::tempdir;

fn cli(cwd: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rust-rag"));
    let profile = cwd.parent().unwrap().join("profile");
    command
        .current_dir(cwd)
        .env_remove("RUST_RAG_CONFIG")
        .env_remove("RUST_RAG_MERGE_CONFIG")
        .env_remove("RUST_RAG_DB")
        .env_remove("RUST_RAG_TOKENIZER")
        .env("HOME", &profile)
        .env("XDG_CONFIG_HOME", profile.join("xdg"))
        .arg("--json");
    command
}

fn json(out: Output) -> Result<Value> {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(serde_json::from_slice(&out.stdout)?)
}

fn run(dir: &Path, args: &[&str]) -> Result<Value> {
    json(cli(dir).args(args).output()?)
}

fn blocked(dir: &Path, args: &[&str]) -> Result<()> {
    let out = cli(dir).args(args).output()?;
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let message = String::from_utf8_lossy(&out.stderr);
    assert!(
        message.contains("rust-rag trust grant"),
        "{args:?} {message}"
    );
    assert!(!message.contains("DO_NOT_PRINT"));
    Ok(())
}

#[test]
fn discovery_blocks_all_effects_before_loading_project_settings() -> Result<()> {
    let temp = tempdir()?;
    let dir = temp.path().join("project");
    fs::create_dir(&dir)?;
    fs::write(
        dir.join("rag.toml"),
        r#"
[paths]
roots = ["missing"]
database = "output/index.sqlite3"
tokenizer = "missing.json"
[retrieval]
mode = "vector"
[providers.vectors]
base_url = "https://invalid.example/v1"
api_key_env = "DO_NOT_PRINT"
[embeddings]
provider = "vectors"
model = "DO_NOT_PRINT"
[cache]
enabled = true
"#,
    )?;
    assert_eq!(run(&dir, &["config-path"])?["requires_trust"], true);
    assert_eq!(run(&dir, &["config", "validate"])?["valid"], true);
    assert_eq!(run(&dir, &["trust", "status"])?["trusted"], false);
    for args in [
        &["index", "--dry-run"][..],
        &["index"],
        &["credential", "check", "embeddings"],
        &["cache", "clear"],
        &["cache", "stats"],
        &["context"],
        &["fit"],
        &["ask", "question"],
        &["search", "question"],
        &["status"],
        &["--config", "rag.toml", "--require-trust", "status"],
    ] {
        blocked(&dir, args)?;
    }
    for args in [&["doctor"][..], &["doctor", "--online"]] {
        let out = cli(&dir).args(args).output()?;
        assert!(!out.status.success());
        assert!(out.stderr.is_empty());
        let report: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(report["ok"], false);
        assert_eq!(report["checks"].as_array().unwrap().len(), 1);
        assert_eq!(report["checks"][0]["name"], "trust");
        assert!(!report.to_string().contains("DO_NOT_PRINT"));
    }
    assert_eq!(fs::read_dir(&dir)?.count(), 1);
    assert!(!temp.path().join("profile").exists());
    Ok(())
}

#[test]
fn only_granted_revision_is_auto_loaded_and_revocation_survives_restoring_toml() -> Result<()> {
    let temp = tempdir()?;
    let dir = temp.path().join("project");
    fs::create_dir(&dir)?;
    let cfg = dir.join("rag.toml");
    run(&dir, &["init"])?;
    let original = fs::read(&cfg)?;
    fs::write(dir.join("guide.md"), "asteroid")?;
    blocked(&dir, &["index"])?;
    assert_eq!(run(&dir, &["trust", "grant"])?["trusted"], true);
    assert_eq!(run(&dir, &["index"])?["updated"], 1);
    let pinned = ["--config", "rag.toml", "--require-trust"];
    let check = [pinned.as_slice(), &["trust", "status"]].concat();
    let grant = run(&dir, &check)?;
    assert_eq!(grant["trusted"], true);
    assert_eq!(grant["revision"].as_str().unwrap().len(), 64);
    assert_eq!(
        run(&dir, &[pinned.as_slice(), &["status"]].concat())?["files"],
        1
    );
    fs::write(&cfg, "[paths]\ndatabase='elsewhere.db'")?;
    assert_eq!(run(&dir, &check)?["trusted"], false);
    assert!(run(&dir, &check)?["revision"].is_null());
    blocked(&dir, &["index"])?;
    blocked(&dir, &[pinned.as_slice(), &["index"]].concat())?;
    assert!(!dir.join("elsewhere.db").exists());

    // Deliberate overrides don't persist a grant.
    assert_eq!(run(&dir, &["-c", "rag.toml", "status"])?["indexed"], false);
    let output = cli(&dir)
        .env("RUST_RAG_CONFIG", &cfg)
        .arg("status")
        .output()?;
    assert_eq!(json(output)?["indexed"], false);
    assert_eq!(run(&dir, &check)?["trusted"], false);
    run(&dir, &["trust", "grant"])?;
    fs::write(&cfg, &original)?;
    blocked(&dir, &["status"])?;
    run(&dir, &["trust", "grant"])?;
    fs::remove_file(&cfg)?;
    assert_eq!(run(&dir, &["trust", "revoke"])?["trusted"], false);
    run(&dir, &["trust", "revoke"])?;
    fs::write(&cfg, original)?;
    blocked(&dir, &["status"])?;
    Ok(())
}

#[test]
fn trust_binds_to_checkout_and_symlink_target_and_cannot_be_set_in_toml() -> Result<()> {
    let temp = tempdir()?;
    let a = temp.path().join("a");
    let b = temp.path().join("b");
    fs::create_dir(&a)?;
    fs::create_dir(&b)?;
    let first = temp.path().join("first.toml");
    let second = temp.path().join("second.toml");
    fs::write(&first, "")?;
    fs::write(&second, "")?;
    let link = a.join("rag.toml");
    symlink(&first, &link)?;
    symlink(&first, b.join("rag.toml"))?;
    run(&a, &["trust", "grant"])?;
    assert_eq!(run(&a, &["trust", "status"])?["trusted"], true);
    blocked(&b, &["status"])?;
    fs::remove_file(&link)?;
    symlink(second, &link)?;
    blocked(&a, &["status"])?;
    fs::write(&link, "[trust]\ntrusted=true")?;
    blocked(&a, &["status"])?;
    for args in [["config", "validate"], ["trust", "grant"]] {
        assert!(!cli(&a).args(args).output()?.status.success());
    }
    assert_eq!(run(&a, &["trust", "status"])?["trusted"], false);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn project_cannot_supply_grants_from_a_nested_profile() -> Result<()> {
    let temp = tempdir()?;
    let dir = temp.path().join("project");
    fs::create_dir(&dir)?;
    fs::write(dir.join("rag.toml"), "")?;
    let out = cli(&dir)
        .env("XDG_CONFIG_HOME", dir.join("profile"))
        .args(["trust", "grant"])
        .output()?;
    assert!(!out.status.success());
    assert!(!dir.join("profile").exists());
    Ok(())
}
