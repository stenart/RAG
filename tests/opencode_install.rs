use std::{fs, path::Path, process::Command};

use anyhow::Result;
use serde_json::Value;
use tempfile::tempdir;

fn cli(cwd: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_rust-rag"));
    c.current_dir(cwd)
        .env("XDG_CONFIG_HOME", cwd.join("user config"))
        .env("RUST_RAG_CONFIG", cwd.join("nonexistent.toml"))
        .args(["--json", "opencode"]);
    c
}

fn run(dir: &Path, args: &[&str]) -> Result<Value> {
    let out = cli(dir).args(args).output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(serde_json::from_slice(&out.stdout)?)
}

#[test]
fn install_is_idempotent_and_does_not_require_rag_or_edit_host_config() -> Result<()> {
    let d = tempdir()?;
    let dir = d.path().join("project with spaces");
    fs::create_dir(&dir)?;
    fs::write(dir.join("opencode.json"), "{}")?;
    assert_eq!(run(&dir, &["status"])?["state"], "missing");
    assert!(!dir.join(".opencode").exists());
    for (scope, root) in [
        (vec![], dir.join(".opencode")),
        (vec!["--user"], dir.join("user config/opencode")),
    ] {
        let install = || run(&dir, &[&["install"][..], &scope].concat());
        let installed = install()?;
        assert_eq!(installed["changed"], true);
        let target = root.join("plugins/rust-rag.js");
        assert_eq!(
            fs::read(&target)?,
            include_bytes!("../opencode/rust-rag.js").as_slice()
        );
        assert_eq!(install()?["changed"], false);
        assert_eq!(
            run(&dir, &[&["status"][..], &scope].concat())?["state"],
            "current"
        );
    }
    assert_eq!(fs::read_to_string(dir.join("opencode.json"))?, "{}");
    Ok(())
}

#[test]
fn replace_saves_both_previous_adapters_and_removes_duplicate_registration() -> Result<()> {
    let d = tempdir()?;
    let dir = d.path();
    let plugins = dir.join(".opencode/plugins");
    let singular = dir.join(".opencode/plugin");
    fs::create_dir_all(&singular)?;
    fs::write(singular.join("rust-rag.js"), "old JS")?;
    assert_eq!(run(dir, &["status"])?["state"], "legacy");
    assert!(!cli(dir).arg("install").output()?.status.success());
    fs::create_dir_all(&plugins)?;
    fs::write(plugins.join("rust-rag.js"), "custom JS")?;
    fs::write(plugins.join("rust-rag.ts"), "legacy TS")?;
    fs::write(plugins.join("other.ts"), "other")?;
    assert_eq!(run(dir, &["status"])?["state"], "legacy");
    assert!(!cli(dir).arg("install").output()?.status.success());
    assert_eq!(
        fs::read_to_string(plugins.join("rust-rag.ts"))?,
        "legacy TS"
    );
    let result = run(dir, &["install", "--replace"])?;
    let backups = result["backups"].as_array().unwrap();
    assert_eq!(backups.len(), 3);
    assert_eq!(
        fs::read_to_string(backups[0].as_str().unwrap())?,
        "legacy TS"
    );
    assert_eq!(fs::read_to_string(backups[1].as_str().unwrap())?, "old JS");
    assert_eq!(
        fs::read_to_string(backups[2].as_str().unwrap())?,
        "custom JS"
    );
    assert!(!singular.join("rust-rag.js").exists());
    assert_eq!(fs::read_to_string(plugins.join("other.ts"))?, "other");
    assert!(!plugins.join("rust-rag.ts").exists());
    assert_eq!(run(dir, &["status"])?["state"], "current");
    Ok(())
}

#[cfg(unix)]
#[test]
fn installer_does_not_follow_plugin_directory_or_file_symlinks() -> Result<()> {
    use std::os::unix::fs::symlink;
    let d = tempdir()?;
    let dir = d.path();
    let config = dir.join(".opencode");
    fs::create_dir(&config)?;
    let plugins = config.join("plugins");
    symlink(dir, &plugins)?;
    let replace = || cli(dir).args(["install", "--replace"]).output();
    assert!(!replace()?.status.success());
    assert!(!dir.join("rust-rag.js").exists());
    fs::remove_file(&plugins)?;
    fs::create_dir(&plugins)?;
    fs::write(dir.join("custom"), "protected")?;
    symlink(dir.join("custom"), plugins.join("rust-rag.js"))?;
    assert!(!replace()?.status.success());
    assert_eq!(fs::read_to_string(dir.join("custom"))?, "protected");
    Ok(())
}
