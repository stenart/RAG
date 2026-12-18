use std::{collections::BTreeSet, fs, process::Command};

use anyhow::Result;
use rust_rag::{Config, config::EXAMPLE, settings};

#[test]
fn annotated_reference_is_current_and_usable_offline() -> Result<()> {
    let template = settings::generate();
    assert_eq!(template, EXAMPLE.replace("\r\n", "\n"));
    let fields = settings::fields();
    let paths: BTreeSet<_> = fields.iter().map(|f| f.path).collect();
    assert_eq!(paths.len(), fields.len());
    for field in &fields {
        assert!(!field.help.is_empty());
        assert!(template.contains(field.help), "{}", field.path);
        let key = field.path.rsplit('.').next().unwrap();
        assert!(template.contains(&format!("{key} = ")), "{}", field.path);
    }
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rag.toml");
    let cfg = Config::validate_layers(&[(path, template)])?;
    assert_eq!(cfg.retrieval.mode, rust_rag::config::Mode::Lexical);
    assert!(!cfg.reranker.enabled);
    assert!(cfg.plugins.is_empty());
    assert_eq!(cfg.chat.provider, "local");
    assert_eq!(cfg.embeddings.base_url, cfg.chat.base_url);
    Ok(())
}

#[test]
fn generation_is_independent_of_active_settings_and_preserves_existing_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let output = dir.path().join("rag.example.toml");
    fs::write(dir.path().join("rag.toml"), "broken=:PRIVATE")?;
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_rust-rag"))
            .current_dir(dir.path())
            .env("RUST_RAG_CONFIG", "rag.toml")
            .args(["--json", "config", "generate"])
            .args(args)
            .output()
    };
    let printed = run(&[])?;
    assert!(printed.status.success());
    let json: serde_json::Value = serde_json::from_slice(&printed.stdout)?;
    assert_eq!(json["toml"], settings::generate());
    let create = ["--output", "rag.example.toml"];
    assert!(run(&create)?.status.success());
    assert_eq!(fs::read_to_string(&output)?, settings::generate());
    assert!(run(&["--check"])?.status.success());
    fs::write(&output, "PRIVATE")?;
    for args in [create.as_slice(), &["--check"]] {
        let o = run(args)?;
        assert!(!o.status.success());
        assert!(!String::from_utf8_lossy(&o.stderr).contains("PRIVATE"));
        assert_eq!(fs::read_to_string(&output)?, "PRIVATE");
    }
    Ok(())
}
