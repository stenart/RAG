use std::{fs, path::Path, process::Command};

use anyhow::Result;
use rust_rag::{Config, IndexOptions, Rag};
use serde_json::Value;
use tempfile::tempdir;

#[test]
fn offline_demo_indexes_each_format_with_citations() -> Result<()> {
    let dir = tempdir()?;
    let mut config = Config::load("examples/demo.toml")?;
    config.paths.database = dir.path().join("store/db.sqlite3");
    let rag = Rag::new(config)?;
    assert!(!rag.status()?.indexed);
    assert_eq!(rag.index(Default::default())?.updated, 5);
    assert_eq!(rag.status()?.files, 5);
    for (query, file, location) in [
        ("rollback", "handbook.pdf", "page 3"),
        ("Final", "team.docx", "document body"),
        ("Berne", "plans.xlsx", "sheet Q2"),
        ("canary", "operations.md", ""),
        ("retry_delay", "backoff.py", ""),
    ] {
        let hits = rag.search(query, Some(1))?;
        assert_eq!(hits.len(), 1);
        assert!(hits[0].path.ends_with(file), "unexpected hit {hits:?}");
        assert_eq!(hits[0].location, location);
        assert_eq!(hits[0].id, 1);
    }
    assert!(rag.ask("unfindableword", None)?.sources.is_empty());
    assert!(rag.search(" - * () \";", None)?.is_empty());
    assert!(rag.search("", None).is_err());
    assert!(rag.search("test", Some(51)).is_err());
    Ok(())
}

#[test]
fn paths_filters_and_reserved_files() -> Result<()> {
    let tmp = tempdir()?;
    let base = tmp.path();
    let config = base.join("settings.toml");
    fs::write(
        &config,
        r#"
[paths]
roots = [".", "a.rs", "docs", "docs/x.skip.md"]
database = "store/custom.json"
tokenizer = "tokens.json"
[cache]
path = "cache.json"
[files]
exclude = ["**/private/**", "**/*.skip.md"]
max_bytes = 40
"#,
    )?;
    fs::write(
        base.join("tokens.json"),
        include_bytes!("../examples/tokenizer.json"),
    )?;
    for dir in ["target", "docs/private", "node_modules", ".hidden"] {
        fs::create_dir_all(base.join(dir))?;
    }
    fs::write(base.join(".gitignore"), "deny.md\n")?;
    fs::write(base.join("cache.json"), "reserved")?;
    for file in [
        "a.rs",
        "docs/ok.MD",
        "target/no.rs",
        "deny.md",
        ".hidden/test.py",
        "docs/private/no.md",
        "image.png",
        "node_modules/npm.js",
        "docs/x.skip.md",
    ] {
        fs::write(base.join(file), "one")?;
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(base.join("a.rs"), base.join("alias.rs"))?;
    fs::write(base.join("large.md"), "x".repeat(41))?;
    let rag = Rag::open(config)?;
    let plan = rag.plan()?;
    assert_eq!(plan.files.len(), 2, "{plan:?}");
    assert_eq!(plan.oversized.len(), 1);
    assert!(!base.join("store").exists());
    rag.index(Default::default())?;
    assert_eq!(rag.plan()?.files, plan.files);
    assert_eq!(rag.plan()?.oversized, plan.oversized);
    assert_eq!(rag.index(Default::default())?.unchanged, 2);
    Ok(())
}

#[test]
fn detects_changes_prunes_files_and_rolls_back_extraction_errors() -> Result<()> {
    let tmp = tempdir()?;
    let base = tmp.path();
    let cfg = base.join("rag.toml");
    fs::write(&cfg, "[files]\nextensions = ['abc']")?;
    let a = base.join("a.abc");
    let b = base.join("b.abc");
    fs::write(&a, "carrot")?;
    fs::write(&b, "cabbage")?;
    fs::write(base.join("omitted.md"), "carrot")?;
    let rag = Rag::open(&cfg)?;
    assert_eq!(rag.index(Default::default())?.updated, 2);
    fs::write(&a, "turnip")?;
    fs::write(&b, [0, 0xff])?;
    assert!(rag.index(Default::default()).is_err());
    assert_eq!(rag.search("carrot", None)?.len(), 1);
    let report = rag.index(IndexOptions {
        skip_errors: true,
        rebuild: false,
    })?;
    assert_eq!(
        (report.updated, report.removed, report.skipped.len()),
        (1, 1, 1)
    );
    assert!(rag.search("carrot cabbage", None)?.is_empty());
    assert_eq!(rag.search("turnip", None)?.len(), 1);
    fs::remove_file(a)?;
    fs::remove_file(b)?;
    assert_eq!(rag.index(Default::default())?.removed, 1);
    assert_eq!(rag.status()?.chunks, 0);
    assert!(rag.search("turnip", None)?.is_empty());
    Ok(())
}

#[test]
fn tokenizer_content_and_settings_invalidate_stale_chunks() -> Result<()> {
    let tmp = tempdir()?;
    let base = tmp.path();
    let cfg = base.join("rag.toml");
    fs::write(
        &cfg,
        "[paths]\ntokenizer='tok.json'\n[chunking]\nsize=2\noverlap=1",
    )?;
    let tokenizer = base.join("tok.json");
    let json = include_str!("../examples/tokenizer.json");
    fs::write(&tokenizer, json)?;
    fs::write(base.join("a.md"), "One two three four")?;
    let rag = Rag::open(&cfg)?;
    assert_eq!(rag.index(Default::default())?.chunks, 3);
    assert_eq!(rag.search("four", None)?[0].text, "three four");
    fs::write(&tokenizer, "invalid json")?;
    assert!(!rag.status()?.settings_match);
    assert!(rag.search("four", None).is_err());
    assert!(rag.index(Default::default()).is_err());
    fs::write(&tokenizer, format!("{json}\n"))?;
    assert_eq!(rag.index(Default::default())?.updated, 1);
    assert_eq!(rag.index(Default::default())?.unchanged, 1);
    let report = rag.index(IndexOptions {
        rebuild: true,
        skip_errors: false,
    })?;
    assert_eq!(report.updated, 1);
    Ok(())
}

fn cli(cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rust-rag"));
    cmd.current_dir(cwd)
        .env("RUST_RAG_MERGE_CONFIG", "0")
        .env_remove("RUST_RAG_DB")
        .env_remove("RUST_RAG_TOKENIZER")
        .env("RUST_RAG_CONFIG", "nested/project settings.toml")
        .arg("--json");
    cmd
}

#[test]
fn cli_init_and_overrides_resolve_from_caller() -> Result<()> {
    let dir = tempdir()?;
    let cwd = dir.path();
    assert!(cli(cwd).arg("init").output()?.status.success());
    assert!(!cli(cwd).arg("init").output()?.status.success());
    fs::write(cwd.join("work.md"), "unicorn")?;
    fs::write(cwd.join("other.cpp"), "const int example = 42;")?;
    fs::write(
        cwd.join("tokenizer.json"),
        include_bytes!("../examples/tokenizer.json"),
    )?;
    let run = |args: &[&str]| -> Result<Value> {
        let out = cli(cwd)
            .args([
                "--root",
                "work.md",
                "--root",
                "other.cpp",
                "--database",
                "my db",
            ])
            .env("RUST_RAG_TOKENIZER", "tokenizer.json")
            .args(args)
            .output()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(serde_json::from_slice(&out.stdout)?)
    };
    assert_eq!(
        run(&["index", "--dry-run"])?["files"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(!cwd.join("my db").exists());
    assert_eq!(run(&["index"])?["updated"], 2);
    assert!(cwd.join("my db").is_file());
    assert_eq!(
        run(&["search", "--", "--unicorn"])?["hits"][0]["text"],
        "unicorn"
    );
    assert_eq!(run(&["status"])?["settings_match"], true);
    Ok(())
}

#[test]
fn rejects_mistyped_or_dangerous_settings_and_foreign_databases() -> Result<()> {
    let dir = tempdir()?;
    let cfg = dir.path().join("rag.toml");
    for invalid in [
        "[paths]\nroot=['.']",
        "[files]\nexclude=['[unclosed']",
        "[paths]\nroots=[]",
        "[paths]\ndatabase=''",
        "[chunking]\nsize=10\noverlap=10",
        "[retrieval]\ntop_k=0",
        "embedding_batch_size=0",
        "[chat]\nmodel='unbound'",
        "[chat]\nprovider='openai'\ntokenizer_source='remote'",
    ] {
        fs::write(&cfg, invalid)?;
        assert!(Rag::open(&cfg).is_err(), "{invalid}");
    }
    for role in ["chat", "embeddings", "reranker"] {
        let model = format!(
            "[providers.mock]\nbase_url='https://models.invalid/v1'\n[{role}]\nprovider='mock'\nmodel='test'"
        );
        fs::write(&cfg, format!("{model}\ntokenizer_source='remote'"))?;
        Rag::open(&cfg)?;
        for invalid in [
            "tokenizer_source='unknown'",
            "tokenizer_source='remote'\ntokenize_field='model'",
            "tokenizer_source='remote'\ntokenize_endpoint='https://other.example/tokenize'",
            "tokenizer_source='remote'\ntokenize_endpoint='//other.example/tokenize'",
            "tokenizer_source='remote'\ntokenize_endpoint='/tokenize?key=unsafe'",
            "tokenize_endpoint='/v1/tokenize'",
        ] {
            fs::write(&cfg, format!("{model}\n{invalid}"))?;
            assert!(Rag::open(&cfg).is_err(), "{role} {invalid}");
        }
    }
    let db = rusqlite::Connection::open(dir.path().join("important.db"))?;
    db.execute_batch("CREATE TABLE files(value TEXT); INSERT INTO files VALUES ('protected');")?;
    fs::write(&cfg, "[paths]\ndatabase='important.db'")?;
    assert!(Rag::open(cfg)?.index(Default::default()).is_err());
    let saved: String = db.query_row("SELECT value FROM files", [], |row| row.get(0))?;
    assert_eq!(saved, "protected");
    Ok(())
}
