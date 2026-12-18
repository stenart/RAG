use std::{fs, path::Path, process::Command};

use anyhow::Result;
use serde_json::Value;
#[cfg(unix)]
use serde_json::json;
use tempfile::tempdir;

// Set variables on child processes only so tests are independent under cargo test.
fn cli(cwd: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rust-rag"));
    command
        .current_dir(cwd)
        .env_remove("RUST_RAG_CONFIG")
        .env_remove("RUST_RAG_MERGE_CONFIG")
        .env_remove("RUST_RAG_DB")
        .env_remove("RUST_RAG_TOKENIZER")
        .env("HOME", cwd.join("home"))
        .env("XDG_CONFIG_HOME", cwd.join("xdg"))
        .arg("--json");
    // Known Folders are real user locations, even with a temporary HOME.
    #[cfg(windows)]
    command.env("RUST_RAG_MERGE_CONFIG", "0");
    command
}

fn run(command: &mut Command) -> Result<Value> {
    let out = command.output()?;
    assert!(
        out.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(serde_json::from_slice(&out.stdout)?)
}

fn fails(command: &mut Command, expected: &str) -> Result<()> {
    let out = command.output()?;
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && error.contains(expected),
        "{command:?}: {error}"
    );
    Ok(())
}

#[test]
fn explicit_and_environment_paths_beat_local_without_fallback() -> Result<()> {
    let temp = tempdir()?;
    let cwd = temp.path();
    fs::write(cwd.join("rag.toml"), "")?;
    let custom = "config folder/flag.toml";
    let env = "environment.toml";
    run(cli(cwd)
        .env("RUST_RAG_CONFIG", env)
        .args(["--config", custom, "init"]))?;
    assert!(cwd.join(custom).is_file());
    assert!(!cwd.join(env).exists());
    run(cli(cwd).env("RUST_RAG_CONFIG", env).arg("init"))?;
    for (args, file) in [
        (&["config-path"][..], env),
        (&["--config", custom, "config-path"][..], custom),
    ] {
        let output = run(cli(cwd).env("RUST_RAG_CONFIG", env).args(args))?;
        let selected = Path::new(output["config"].as_str().unwrap());
        assert!(selected.is_absolute());
        assert_eq!(selected.canonicalize()?, cwd.join(file).canonicalize()?);
    }
    fails(
        cli(cwd)
            .env("RUST_RAG_CONFIG", env)
            .args(["--config", "missing.toml", "config-path"]),
        "missing.toml",
    )?;
    fails(
        cli(cwd)
            .env("RUST_RAG_CONFIG", "missing.toml")
            .arg("status"),
        "missing.toml",
    )?;
    Ok(())
}

// dirs uses system Known Folders on Windows. Do not write to the real user
// directory in tests that require substituting a temporary home.
#[cfg(unix)]
fn user_dir(cwd: &Path) -> std::path::PathBuf {
    if cfg!(target_os = "macos") {
        cwd.join("home/Library/Application Support/rust-rag")
    } else {
        cwd.join("xdg/rust-rag")
    }
}

#[cfg(unix)]
#[test]
fn absent_then_user_then_project_config() -> Result<()> {
    let temp = tempdir()?;
    let cwd = temp.path().canonicalize()?;
    let user = user_dir(&cwd).join("rag.toml");
    assert_eq!(
        run(cli(&cwd).arg("config-path"))?,
        json!({"config": null, "configs":[], "requires_trust": false})
    );
    assert!(!user.exists());
    assert!(!cli(&cwd).arg("status").output()?.status.success());

    run(cli(&cwd).args(["init", "--user"]))?;
    assert_eq!(
        run(cli(&cwd).arg("config-path"))?,
        json!({"config": user, "configs":[user], "requires_trust": false})
    );
    let original = fs::read(&user)?;
    assert!(
        !cli(&cwd)
            .args(["init", "--user"])
            .output()?
            .status
            .success()
    );

    run(cli(&cwd).arg("init"))?;
    assert_eq!(
        run(cli(&cwd).arg("config-path"))?,
        json!({"config": cwd.join("rag.toml"), "configs":[user, cwd.join("rag.toml")], "requires_trust": true})
    );
    let project: toml::Table = toml::from_str(&fs::read_to_string(cwd.join("rag.toml"))?)?;
    assert_eq!(project.len(), 1);
    assert_eq!(project["paths"]["roots"][0].as_str(), Some("."));
    assert_eq!(
        project["paths"]["database"].as_str(),
        Some(".rust-rag/index.sqlite3")
    );
    assert_eq!(fs::read(&user)?, original);
    Ok(())
}

#[cfg(unix)]
#[test]
fn user_config_anchors_relative_paths_and_invalid_local_config_blocks_fallback() -> Result<()> {
    let temp = tempdir()?;
    let cwd = temp.path().canonicalize()?;
    let dir = user_dir(&cwd);
    fs::create_dir_all(dir.join("notes"))?;
    fs::write(
        dir.join("rag.toml"),
        "[paths]\nroots = ['notes']\ndatabase = 'store/index.db'\ntokenizer = 'tokens.json'",
    )?;
    fs::write(
        dir.join("tokens.json"),
        include_bytes!("../examples/tokenizer.json"),
    )?;
    fs::write(dir.join("notes/topic.md"), "Turnstile")?;
    assert_eq!(run(cli(&cwd).arg("index"))?["updated"], 1);
    assert!(dir.join("store/index.db").is_file());
    assert_eq!(
        run(cli(&cwd).args(["search", "turnstile"]))?["hits"][0]["text"],
        "Turnstile"
    );
    assert!(!cwd.join("store").exists());

    let local = cwd.join("rag.toml");
    fs::create_dir(&local)?;
    fails(cli(&cwd).arg("config-path"), "rag.toml")?;
    fs::remove_dir(&local)?;
    fs::write(&local, "[invalid")?;
    assert_eq!(
        run(cli(&cwd).arg("config-path"))?,
        json!({"config": local, "configs":[dir.join("rag.toml"), local], "requires_trust": true})
    );
    fails(cli(&cwd).arg("status"), "rag.toml")?;
    fs::remove_file(&local)?;
    std::os::unix::fs::symlink("missing.toml", &local)?;
    fails(cli(&cwd).arg("config-path"), "rag.toml")?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn linux_uses_home_when_xdg_is_unset() -> Result<()> {
    let temp = tempdir()?;
    let cwd = temp.path().canonicalize()?;
    let file = cwd.join("home/.config/rust-rag/rag.toml");
    fs::create_dir_all(file.parent().unwrap())?;
    fs::write(&file, "")?;
    assert_eq!(
        run(cli(&cwd).env_remove("XDG_CONFIG_HOME").arg("config-path"))?,
        json!({"config": file, "configs":[file], "requires_trust": false})
    );
    assert_eq!(
        run(cli(&cwd).arg("config-path"))?,
        json!({"config": null, "configs":[], "requires_trust": false})
    );
    Ok(())
}
